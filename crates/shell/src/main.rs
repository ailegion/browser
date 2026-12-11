//! The browser executable.
//!
//! Open a window, own the wgpu device and vello renderer, run tabs on
//! their own threads, show the frames the active one paints, forward
//! resize, scroll, pointer and keyboard input. `--smoke` renders one frame
//! and exits; `--screenshot FILE` saves the page once it has loaded and
//! exits.
//!
//! Until the tab strip lands (Phase 2 item 6) tabs are driven from the
//! keyboard: Ctrl+T opens one at the start URL, Ctrl+W closes the current
//! one, Ctrl+Tab and Ctrl+Shift+Tab cycle, Ctrl+1 to Ctrl+9 select. A
//! middle click on a link opens it in a background tab.
//!
//! See plan/02-architecture.md, "Shell".

#![forbid(unsafe_code)]
// A release build is a window program on Windows: starting it opens the
// browser and no console. Its log lines go where its output is redirected
// to, and nowhere otherwise. A debug build keeps its console.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use browser_chrome::{Chrome, ChromeAction, Key as ChromeKey, KeyInput, TabInfo};
use browser_ipc_types::{
    Cursor as PageCursor, Key as PageKey, MouseButton as PageButton, ShellToTab, TabId, TabToShell, Viewport,
};
use browser_net::NetService;
use browser_tab::{TabHandle, TabOutput, WebStorage, spawn_tab};
use url::Url;
use vello::kurbo::{Affine, Rect, RoundedRect};
use vello::peniko::{Color, Fill};
use vello::util::{RenderContext, RenderSurface};
use vello::wgpu;
use vello::{AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{ElementState, Ime, Modifiers, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Window, WindowId};

/// Console messages kept per tab, the oldest dropped first.
const CONSOLE_LIMIT: usize = 1000;
/// History rows the address bar lists at most, below the typed one.
const SUGGESTIONS: usize = 8;
/// Window background while there is no page yet.
const CLEAR: Color = Color::from_rgb8(0x1e, 0x1e, 0x2e);
const ACCENT: Color = Color::from_rgb8(0x89, 0xb4, 0xfa);
const DEFAULT_URL: &str = "https://example.com/";
const LINE_SCROLL_PX: f32 = 40.0;
/// In screenshot mode, give up waiting for resources after this long.
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(25);

struct Options {
    /// Render one frame, then exit with status 0. Used by CI.
    smoke: bool,
    /// Save the loaded page to this PNG and exit.
    screenshot: Option<PathBuf>,
    /// The screenshot is the whole window, toolbar included.
    with_chrome: bool,
    width: f64,
    height: f64,
    url: Option<Url>,
}

fn parse_args() -> Result<Options> {
    let mut opts = Options {
        smoke: false,
        screenshot: None,
        with_chrome: false,
        width: 1280.0,
        height: 720.0,
        url: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => opts.smoke = true,
            "--screenshot" => {
                let path = args.next().context("--screenshot needs a file path")?;
                opts.screenshot = Some(PathBuf::from(path));
            }
            "--with-chrome" => opts.with_chrome = true,
            "--width" => {
                opts.width = args.next().context("--width needs a number")?.parse()?;
            }
            "--height" => {
                opts.height = args.next().context("--height needs a number")?.parse()?;
            }
            other if other.starts_with("--") => anyhow::bail!("unknown argument: {other}"),
            other => {
                // The same rules as the address bar.
                let url = browser_chrome::url_from_input(other).with_context(|| format!("invalid url: {other}"))?;
                opts.url = Some(url);
            }
        }
    }
    Ok(opts)
}

/// Events from tab threads, delivered through winit's proxy.
#[derive(Debug)]
enum UserEvent {
    Tab(TabId, TabOutput),
}

/// Everything that exists only while a window is open.
struct Active {
    window: Arc<Window>,
    surface: RenderSurface<'static>,
    renderer: Renderer,
    scene: Scene,
    frames_rendered: u64,
}

/// What the shell mirrors of one tab. Navigation truth lives in the tab.
struct Tab {
    handle: TabHandle,
    /// Latest frame from the tab, in physical pixels.
    page: Option<Scene>,
    loading: bool,
    title: Option<String>,
    url: Option<Url>,
    can_go_back: bool,
    can_go_forward: bool,
    cursor: CursorIcon,
    /// The caret of the page's focused text control, in logical pixels
    /// within the page, for the IME.
    caret: Option<(f32, f32, f32, f32)>,
    /// The navigation under way was typed in the address bar: its visit
    /// counts as typed in the history.
    typed: bool,
    /// The developer console's messages for the current document, the
    /// last `CONSOLE_LIMIT` (shown by the console panel).
    console: std::collections::VecDeque<(browser_ipc_types::ConsoleLevel, String, Option<String>)>,
}

struct App {
    options: Options,
    context: RenderContext,
    proxy: EventLoopProxy<UserEvent>,
    net: Option<Arc<NetService>>,
    /// The browser's local storage (`localStorage`), shared by every tab.
    storage: Arc<WebStorage>,
    /// The browsing history in the profile; none when the profile could
    /// not be opened, or for a screenshot run.
    history: Option<browser_store::HistoryService>,
    active: Option<Active>,
    /// The toolbar above the page.
    chrome: Chrome,
    clipboard: Option<arboard::Clipboard>,
    tabs: Vec<Tab>,
    /// Index into `tabs` of the one shown.
    current: usize,
    next_tab_id: u64,
    screenshot_deadline: Option<Instant>,
    /// Pointer position in logical pixels while it is over the window.
    cursor_pos: Option<(f32, f32)>,
    /// The pointer was last over the page (else the chrome), so the page
    /// gets a leave when it crosses into the chrome.
    pointer_on_page: bool,
    /// The last button press went to the chrome; its release goes there too.
    press_in_chrome: bool,
    /// A primary button is held since a press on the page: pointer moves
    /// keep going to the page even over the chrome, so a selection drag can
    /// run past the top edge.
    press_on_page: bool,
    modifiers: Modifiers,
    /// Set when startup fails so the process can exit non-zero from `main`.
    failure: Option<anyhow::Error>,
    /// The timing log: when the first input since the current tab's last
    /// frame was sent, and when that tab's last frame arrived.
    input_sent: std::cell::Cell<Option<Instant>>,
    frame_arrived: Option<Instant>,
}

impl App {
    fn new(options: Options, proxy: EventLoopProxy<UserEvent>) -> Self {
        Self {
            options,
            context: RenderContext::new(),
            proxy,
            net: None,
            storage: Arc::new(WebStorage::new()),
            history: None,
            active: None,
            chrome: Chrome::new(),
            clipboard: None,
            tabs: Vec::new(),
            current: 0,
            next_tab_id: 1,
            screenshot_deadline: None,
            cursor_pos: None,
            pointer_on_page: false,
            press_in_chrome: false,
            press_on_page: false,
            modifiers: Modifiers::default(),
            failure: None,
            input_sent: std::cell::Cell::new(None),
            frame_arrived: None,
        }
    }

    /// Where the page starts below the toolbar, in logical pixels.
    fn page_top(&self) -> f32 {
        self.chrome.height()
    }

    /// Keep the window's IME state in step with the text box that has
    /// the keyboard: the address bar or the find box, else the page's
    /// focused text control (whose caret the tab reports).
    fn sync_ime(&mut self) {
        let Some(active) = &self.active else { return };
        let focused = self.chrome.has_focus();
        let page_top = self.page_top();
        let page_caret = if focused { None } else { self.current_tab().and_then(|t| t.caret) };
        active.window.set_ime_allowed(focused || page_caret.is_some());
        let area = if focused {
            self.chrome.ime_cursor_area()
        } else {
            page_caret.map(|(x, y, w, h)| (x, y + page_top, w, h))
        };
        if let Some((x, y, w, h)) = area {
            active
                .window
                .set_ime_cursor_area(LogicalPosition::new(x, y), LogicalSize::new(w.max(1.0), h.max(1.0)));
        }
        active.window.request_redraw();
    }

    /// Do what the chrome asked for after an interaction.
    fn handle_chrome_actions(&mut self, actions: Vec<ChromeAction>, event_loop: &ActiveEventLoop) {
        for action in actions {
            match action {
                ChromeAction::Navigate(url) => {
                    if let Some(tab) = self.tabs.get_mut(self.current) {
                        tab.typed = true;
                    }
                    self.send_to_current(ShellToTab::Navigate { url });
                }
                ChromeAction::Back => self.send_to_current(ShellToTab::GoBack),
                ChromeAction::Forward => self.send_to_current(ShellToTab::GoForward),
                ChromeAction::Reload => self.send_to_current(ShellToTab::Reload),
                ChromeAction::Stop => self.send_to_current(ShellToTab::Stop),
                ChromeAction::NewTab => self.new_tab(),
                ChromeAction::SelectTab(id) => {
                    if let Some(i) = self.tab_index(id) {
                        self.activate(i);
                    }
                }
                ChromeAction::CloseTab(id) => {
                    if let Some(i) = self.tab_index(id) {
                        self.close_tab(i, event_loop);
                    }
                }
                ChromeAction::CopyText(text) => {
                    if let Some(cb) = self.clipboard()
                        && let Err(e) = cb.set_text(text)
                    {
                        tracing::warn!("clipboard write: {e}");
                    }
                }
                ChromeAction::RequestPaste => {
                    let text = self.clipboard().and_then(|cb| cb.get_text().ok());
                    if let Some(text) = text {
                        let more = self.chrome.paste(&text);
                        self.handle_chrome_actions(more, event_loop);
                    }
                }
                ChromeAction::Find(query) => self.send_to_current(ShellToTab::Find { query }),
                ChromeAction::FindNext { forward } => self.send_to_current(ShellToTab::FindNext { forward }),
                ChromeAction::FindClose => self.send_to_current(ShellToTab::FindClose),
                ChromeAction::FocusPage { forward } => self.send_to_current(ShellToTab::Key {
                    key: PageKey::Tab,
                    code: "Tab".to_owned(),
                    repeat: false,
                    shift: !forward,
                    ctrl: false,
                    alt: false,
                }),
                // The history's matches for the address bar's text.
                ChromeAction::AddressTyped(text) => {
                    let matches = self.history.as_ref().map(|h| h.suggest(&text, SUGGESTIONS)).unwrap_or_default();
                    let list = matches
                        .into_iter()
                        .filter_map(|e| {
                            Some(browser_chrome::Suggestion {
                                url: Url::parse(&e.url).ok()?,
                                title: e.title.unwrap_or_default(),
                            })
                        })
                        .collect();
                    let fill = self
                        .history
                        .as_ref()
                        .and_then(|h| h.autofill(&text))
                        .and_then(|a| Some((a.text, Url::parse(&a.url).ok()?)));
                    self.chrome.set_suggestions(&text, list, fill);
                }
                ChromeAction::RemoveHistory(url) => {
                    if let Some(h) = &self.history {
                        h.remove(url.as_str());
                    }
                }
                ChromeAction::ConsoleEvaluate(code) => self.send_to_current(ShellToTab::Evaluate { code }),
                ChromeAction::ConsoleClear => {
                    if let Some(tab) = self.tabs.get_mut(self.current) {
                        tab.console.clear();
                    }
                }
            }
        }
        self.sync_console_layout();
        self.sync_ime();
    }

    fn clipboard(&mut self) -> Option<&mut arboard::Clipboard> {
        if self.clipboard.is_none() {
            match arboard::Clipboard::new() {
                Ok(cb) => self.clipboard = Some(cb),
                Err(e) => tracing::warn!("clipboard unavailable: {e}"),
            }
        }
        self.clipboard.as_mut()
    }

    fn current_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.current)
    }

    fn current_handle(&self) -> Option<&TabHandle> {
        self.current_tab().map(|t| &t.handle)
    }

    fn start_url(&self) -> Url {
        self.options
            .url
            .clone()
            .unwrap_or_else(|| Url::parse(DEFAULT_URL).expect("static url"))
    }

    fn scale(&self) -> f32 {
        self.active.as_ref().map(|a| a.window.scale_factor()).unwrap_or(1.0) as f32
    }

    /// The page's viewport: the window below the toolbar.
    fn viewport(&self) -> Option<Viewport> {
        let active = self.active.as_ref()?;
        let size = active.window.inner_size();
        let scale = active.window.scale_factor() as f32;
        Some(Viewport {
            width: size.width as f32 / scale,
            // The developer console takes the bottom of the window.
            height: (size.height as f32 / scale - self.page_top() - self.chrome.console_height()).max(1.0),
            scale_factor: scale,
        })
    }

    fn start(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        // The profile's history; a screenshot run leaves the profile alone.
        // Without it the browser still runs, recording nothing.
        if self.options.screenshot.is_none() {
            self.history = match browser_store::default_profile_dir().and_then(browser_store::HistoryService::start) {
                Ok(h) => Some(h),
                Err(e) => {
                    tracing::error!("history not available: {e}");
                    None
                }
            };
        }
        let attributes = Window::default_attributes()
            .with_title("browser")
            .with_inner_size(LogicalSize::new(self.options.width, self.options.height));
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("create window")?,
        );
        let size = window.inner_size();
        let surface = pollster::block_on(self.context.create_surface(
            window.clone(),
            size.width.max(1),
            size.height.max(1),
            wgpu::PresentMode::AutoVsync,
        ))
        .context("create render surface")?;

        let device = &self.context.devices[surface.dev_id].device;
        let renderer = Renderer::new(
            device,
            RendererOptions {
                antialiasing_support: AaSupport::area_only(),
                num_init_threads: NonZeroUsize::new(1),
                ..RendererOptions::default()
            },
        )
        .map_err(|e| anyhow::anyhow!("create vello renderer: {e}"))?;

        tracing::info!(
            adapter = %self.context.devices[surface.dev_id].adapter().get_info().name,
            backend = ?self.context.devices[surface.dev_id].adapter().get_info().backend,
            width = size.width,
            height = size.height,
            scale = window.scale_factor(),
            "window ready"
        );

        let scale = window.scale_factor() as f32;
        self.chrome.resize(size.width as f32 / scale, scale);
        self.chrome.set_window_height(size.height as f32 / scale);
        window.set_ime_allowed(false);
        self.active = Some(Active {
            window,
            surface,
            renderer,
            scene: Scene::new(),
            frames_rendered: 0,
        });

        if !self.options.smoke {
            let url = self.start_url();
            self.open_tab(url, true, None, None)?;
            if self.options.screenshot.is_some() {
                self.screenshot_deadline = Some(Instant::now() + SCREENSHOT_TIMEOUT);
            }
        }
        Ok(())
    }

    /// Start a tab thread on `url`; show it if `activate`.
    /// Open a tab on `url`: the user's own navigation when `referrer` is
    /// none (no `Referer`), else one a page started (a link opened in a
    /// new tab, a form submitted into one), with the page's referrer.
    fn open_tab(&mut self, url: Url, activate: bool, post: Option<browser_ipc_types::PostData>, referrer: Option<browser_ipc_types::NavigationReferrer>) -> Result<()> {
        let net = match &self.net {
            Some(n) => n.clone(),
            None => {
                let n = Arc::new(NetService::new().context("network service")?);
                self.net = Some(n.clone());
                n
            }
        };
        let viewport = self.viewport().context("no window")?;
        let proxy = self.proxy.clone();
        let sink: browser_tab::OutputSink = Box::new(move |id, out| {
            let _ = proxy.send_event(UserEvent::Tab(id, out));
        });
        let id = TabId(self.next_tab_id);
        self.next_tab_id += 1;
        let handle = spawn_tab(id, net, self.storage.clone(), viewport, sink);
        // A form submitted into a new tab POSTs there first thing.
        match post {
            Some(post) => handle.send(ShellToTab::NavigateWithBody { url, post, referrer: referrer.unwrap_or_default() }),
            None => match referrer {
                Some(referrer) => handle.send(ShellToTab::NavigateFrom { url, referrer }),
                None => handle.send(ShellToTab::Navigate { url }),
            },
        }
        self.tabs.push(Tab {
            handle,
            page: None,
            loading: true,
            title: None,
            url: None,
            can_go_back: false,
            can_go_forward: false,
            cursor: CursorIcon::Default,
            caret: None,
            typed: false,
            console: std::collections::VecDeque::new(),
        });
        tracing::info!(tab = id.0, tabs = self.tabs.len(), "tab opened");
        if activate {
            self.activate(self.tabs.len() - 1);
        } else {
            self.sync_chrome_tabs();
            self.update_title();
        }
        Ok(())
    }

    /// A fresh empty tab with the address bar ready for typing.
    fn new_tab(&mut self) {
        let url = Url::parse("about:blank").expect("static url");
        if let Err(e) = self.open_tab(url, true, None, None) {
            tracing::error!("open tab: {e}");
            return;
        }
        self.chrome.focus_address();
        self.sync_ime();
    }

    /// Mirror the tab list into the strip.
    fn sync_chrome_tabs(&mut self) {
        let infos: Vec<TabInfo> = self
            .tabs
            .iter()
            .map(|t| TabInfo {
                id: t.handle.id(),
                title: t
                    .title
                    .clone()
                    .or_else(|| t.url.as_ref().map(|u| u.to_string()))
                    .unwrap_or_default(),
                loading: t.loading,
            })
            .collect();
        let current = self.tabs.get(self.current).map(|t| t.handle.id());
        self.chrome.set_tabs(infos, current);
        if let Some(active) = &self.active {
            active.window.request_redraw();
        }
    }

    fn tab_index(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.handle.id() == id)
    }

    /// Close the tab at `index`: its thread ends and its memory goes with
    /// it. Closing the last tab closes the window.
    fn close_tab(&mut self, index: usize, event_loop: &ActiveEventLoop) {
        if index >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(index);
        let id = tab.handle.id();
        tab.handle.close();
        tracing::info!(tab = id.0, tabs = self.tabs.len(), "tab closed");
        if self.tabs.is_empty() {
            event_loop.exit();
            return;
        }
        // The one to the right takes over, or the new last one.
        let next = if index < self.current || (index == self.current && index == self.tabs.len()) {
            self.current.saturating_sub(1)
        } else {
            self.current
        };
        self.activate(next);
    }

    /// Show the tab at `index`.
    fn activate(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if index != self.current
            && let Some(old) = self.tabs.get(self.current)
        {
            old.handle.send(ShellToTab::MouseLeave);
            // The find bar belongs to the tab it searched.
            if !self.chrome.close_find().is_empty() {
                old.handle.send(ShellToTab::FindClose);
            }
        }
        self.current = index;
        // The console shows the tab now in front.
        let entries = self.current_tab().map(console_entries).unwrap_or_default();
        self.chrome.console_set(entries);
        // Background tabs are not told about resizes; the one coming to
        // the front lays out for the current window if it has to.
        self.send_viewport();
        let page_top = self.page_top();
        if let Some((x, y)) = self.cursor_pos
            && y >= page_top
            && let Some(tab) = self.current_handle()
        {
            tab.send(ShellToTab::MouseMove { x, y: y - page_top });
        }
        // The address bar shows the new tab; an edit in progress is dropped.
        self.chrome.blur();
        if let Some(tab) = self.current_tab() {
            let (url, loading, back, forward) = (tab.url.clone(), tab.loading, tab.can_go_back, tab.can_go_forward);
            match url {
                Some(url) => self.chrome.set_url(&url),
                None => self.chrome.set_url(&Url::parse("about:blank").expect("static url")),
            }
            self.chrome.set_loading(loading);
            self.chrome.set_nav_state(back, forward);
        }
        self.sync_chrome_tabs();
        if let Some(active) = &self.active {
            active.window.set_cursor(self.current_tab().map(|t| t.cursor).unwrap_or_default());
            active.window.request_redraw();
        }
        self.sync_ime();
        self.update_title();
    }

    fn send_viewport(&self) {
        if let (Some(tab), Some(vp)) = (self.current_handle(), self.viewport()) {
            tab.send(ShellToTab::Resize(vp));
            // The page's `outerWidth`/`outerHeight` and `screen`.
            if let Some(active) = &self.active {
                let scale = active.window.scale_factor();
                let outer = active.window.outer_size();
                let window = ((outer.width as f64 / scale) as f32, (outer.height as f64 / scale) as f32);
                let screen = active.window.current_monitor().map_or(window, |m| {
                    let s = m.size();
                    ((s.width as f64 / scale) as f32, (s.height as f64 / scale) as f32)
                });
                tab.send(ShellToTab::Screen { window, screen });
            }
        }
    }

    fn send_to_current(&self, msg: ShellToTab) {
        // The timing log: the first input since the last frame, to measure
        // how long the page takes to answer it.
        if matches!(
            msg,
            ShellToTab::Scroll { .. }
                | ShellToTab::MouseDown { .. }
                | ShellToTab::MouseUp { .. }
                | ShellToTab::Key { .. }
                | ShellToTab::ImeCommit { .. }
                | ShellToTab::Paste { .. }
        ) && self.input_sent.get().is_none()
        {
            self.input_sent.set(Some(Instant::now()));
        }
        if let Some(tab) = self.current_handle() {
            tab.send(msg);
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if width == 0 || height == 0 {
            return;
        }
        self.context
            .resize_surface(&mut active.surface, width, height);
        active.window.request_redraw();
        let scale = active.window.scale_factor() as f32;
        self.chrome.resize(width as f32 / scale, scale);
        self.chrome.set_window_height(height as f32 / scale);
        // The viewport goes once, the console's new place included.
        self.chrome.take_console_layout_changed();
        self.send_viewport();
    }

    /// The console panel opened, closed or changed height: the page gets
    /// the height left.
    fn sync_console_layout(&mut self) {
        if self.chrome.take_console_layout_changed() {
            self.send_viewport();
            if let Some(active) = &self.active {
                active.window.request_redraw();
            }
        }
    }

    /// F12 or Ctrl+Shift+J: the console panel, with the current tab's
    /// messages.
    fn toggle_console(&mut self) {
        let entries = self.current_tab().map(console_entries).unwrap_or_default();
        self.chrome.toggle_console(entries);
        self.sync_console_layout();
    }

    fn render(&mut self) -> Result<()> {
        let started = Instant::now();
        let waited = self.frame_arrived.take().map(|t| started - t);
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let width = active.surface.config.width;
        let height = active.surface.config.height;
        if width == 0 || height == 0 {
            return Ok(());
        }
        let scale = active.window.scale_factor();

        // The page below the toolbar, then the toolbar over it.
        let page_top = (f64::from(self.chrome.height()) * scale).round();
        let page = self.tabs.get(self.current).and_then(|t| t.page.as_ref());
        active.scene.reset();
        match page {
            Some(page) => active.scene.append(page, Some(Affine::translate((0.0, page_top)))),
            None => build_placeholder_scene(&mut active.scene, width, height, page_top, scale),
        }
        self.chrome.draw(&mut active.scene);
        let has_page = page.is_some();

        let handle = &self.context.devices[active.surface.dev_id];
        let frame = match active.surface.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.context.configure_surface(&active.surface);
                active.window.request_redraw();
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                anyhow::bail!("surface validation error while acquiring frame");
            }
        };

        active
            .renderer
            .render_to_texture(
                &handle.device,
                &handle.queue,
                &active.scene,
                &active.surface.target_view,
                &RenderParams {
                    base_color: if has_page { Color::WHITE } else { CLEAR },
                    width,
                    height,
                    antialiasing_method: AaConfig::Area,
                },
            )
            .map_err(|e| anyhow::anyhow!("vello render: {e}"))?;

        let mut encoder = handle
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("blit to surface"),
            });
        let frame_view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        active.surface.blitter.copy(
            &handle.device,
            &mut encoder,
            &active.surface.target_view,
            &frame_view,
        );
        handle.queue.submit([encoder.finish()]);
        frame.present();
        active.frames_rendered += 1;
        // The timing log: the frame's encoding, raster and present (the
        // GPU work is submitted, not waited on), and how long the page's
        // frame waited for it.
        let ms = |d: std::time::Duration| format!("{:.1}", d.as_secs_f64() * 1000.0);
        tracing::info!(
            target: "perf",
            render_ms = ms(started.elapsed()),
            waited_ms = waited.map(ms).unwrap_or_default(),
            frames = active.frames_rendered,
            heap_mib = format!("{:.1}", browser_platform::mib(browser_platform::heap_live())),
            "frame"
        );
        Ok(())
    }

    fn scroll(&self, dx: f32, dy: f32) {
        self.send_to_current(ShellToTab::Scroll { dx, dy });
    }

    fn update_title(&self) {
        let Some(active) = &self.active else { return };
        let mut title = self.current_tab().and_then(|t| t.title.clone()).unwrap_or_default();
        if title.is_empty() {
            title = self.options.url.as_ref().map(|u| u.to_string()).unwrap_or_default();
        }
        let mut title = if title.is_empty() { "browser".to_owned() } else { format!("{title} - browser") };
        if self.tabs.len() > 1 {
            title.push_str(&format!(" [{}/{}]", self.current + 1, self.tabs.len()));
        }
        active.window.set_title(&title);
    }

    fn take_screenshot(&mut self, event_loop: &ActiveEventLoop) {
        // Taking the path out makes this run once even though the loop
        // delivers a few more events before it actually exits.
        let Some(path) = self.options.screenshot.take() else { return };
        self.screenshot_deadline = None;
        let Some(page) = self.tabs.get(self.current).and_then(|t| t.page.as_ref()) else {
            tracing::warn!("no frame to screenshot");
            return;
        };
        let Some(active) = &self.active else { return };
        let width = active.surface.config.width;
        let page_top = (f64::from(self.chrome.height()) * active.window.scale_factor()).round() as u32;
        let (scene, height) = if self.options.with_chrome {
            // The window as composed: the page below the toolbar.
            let mut scene = Scene::new();
            scene.append(page, Some(Affine::translate((0.0, f64::from(page_top)))));
            self.chrome.draw(&mut scene);
            (scene, active.surface.config.height)
        } else {
            // The page only, at the size the tab laid it out for.
            (page.clone(), active.surface.config.height.saturating_sub(page_top).max(1))
        };
        match browser_paint::render_offscreen(&scene, width, height, Color::WHITE) {
            Some(pixels) => match image::RgbaImage::from_raw(width, height, pixels) {
                Some(img) => match img.save(&path) {
                    Ok(()) => tracing::info!("screenshot written to {}", path.display()),
                    Err(e) => self.failure = Some(anyhow::anyhow!("write screenshot: {e}")),
                },
                None => self.failure = Some(anyhow::anyhow!("screenshot buffer size mismatch")),
            },
            None => self.failure = Some(anyhow::anyhow!("offscreen render failed")),
        }
        event_loop.exit();
    }
}

/// Drawn in the page area until the first page frame arrives.
fn build_placeholder_scene(scene: &mut Scene, width: u32, height: u32, top: f64, scale: f64) {
    let w = f64::from(width);
    let h = f64::from(height);
    let inset = 24.0 * scale;
    let panel = RoundedRect::new(inset, top + inset, w - inset, h - inset, 12.0 * scale);
    scene.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::from_rgb8(0x31, 0x32, 0x44),
        None,
        &panel,
    );
    let bar_h = 40.0 * scale;
    let bar = Rect::new(inset, top + inset, w - inset, top + inset + bar_h);
    scene.fill(Fill::NonZero, Affine::IDENTITY, ACCENT, None, &bar);
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.active.is_some() {
            return;
        }
        if let Err(e) = self.start(event_loop) {
            self.failure = Some(e);
            event_loop.exit();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        let UserEvent::Tab(id, out) = event;
        // A closed tab's last messages may still be in flight.
        let Some(index) = self.tabs.iter().position(|t| t.handle.id() == id) else {
            return;
        };
        let is_current = index == self.current;
        match out {
            TabOutput::Frame(scene) => {
                let loading = {
                    let tab = &mut self.tabs[index];
                    tab.page = Some(scene);
                    tab.loading
                };
                if is_current {
                    // The timing log: how long the page took to answer the
                    // first input since its last frame.
                    let now = Instant::now();
                    if let Some(sent) = self.input_sent.take() {
                        tracing::info!(
                            target: "perf",
                            input_to_frame_ms = format!("{:.1}", (now - sent).as_secs_f64() * 1000.0),
                            "page answered input"
                        );
                    }
                    self.frame_arrived = Some(now);
                    // Drawn now, not at the window's next redraw: on
                    // Windows that comes with `WM_PAINT`, which waits for
                    // every pending input message, so a stream of mouse
                    // moves (a thumb drag) held the page's frames off the
                    // screen. Presenting waits for the display, and the
                    // tab paints its next frame only once told this one
                    // was shown: the two go at the screen's rate.
                    if let Err(e) = self.render() {
                        self.failure = Some(e);
                        event_loop.exit();
                        return;
                    }
                    if self.options.screenshot.is_some() && !loading {
                        self.take_screenshot(event_loop);
                    }
                }
                // Shown, or not to be (a background tab, a hidden or
                // minimized window): the tab may paint its next frame.
                if let Some(tab) = self.tabs.get(index) {
                    tab.handle.send(ShellToTab::FrameShown);
                }
            }
            TabOutput::Message(TabToShell::StateChanged {
                title,
                loading,
                url,
                can_go_back,
                can_go_forward,
            }) => {
                // The page's own title, for its history entry.
                if let (Some(history), Some(t)) = (&self.history, title.as_deref())
                    && !t.is_empty()
                {
                    history.set_title(url.as_str(), t);
                }
                let (was_loading, has_page) = {
                    let tab = &mut self.tabs[index];
                    // A typed navigation ends with its load, a failed one
                    // too (no visit then).
                    if !loading {
                        tab.typed = false;
                    }
                    tab.title = title.or_else(|| Some(url.to_string()));
                    tab.url = Some(url.clone());
                    tab.can_go_back = can_go_back;
                    tab.can_go_forward = can_go_forward;
                    let was = tab.loading;
                    tab.loading = loading;
                    (was, tab.page.is_some())
                };
                self.sync_chrome_tabs();
                if is_current {
                    self.chrome.set_url(&url);
                    self.chrome.set_loading(loading);
                    self.chrome.set_nav_state(can_go_back, can_go_forward);
                    self.update_title();
                    if was_loading && !loading && self.options.screenshot.is_some() && has_page {
                        // The last frame painted may predate the final resource;
                        // wait for the frame that follows this state change.
                        self.screenshot_deadline = Some(Instant::now() + Duration::from_millis(500));
                    }
                }
            }
            TabOutput::Message(TabToShell::Cursor(cursor)) => {
                let icon = cursor_icon(cursor);
                self.tabs[index].cursor = icon;
                if is_current && let Some(active) = &self.active {
                    // `cursor: none` hides the pointer over the page.
                    active.window.set_cursor_visible(cursor != PageCursor::None);
                    active.window.set_cursor(icon);
                }
            }
            TabOutput::Message(TabToShell::CursorImage(image)) => {
                // A `cursor: url()` image: a custom cursor with its hotspot.
                let source = winit::window::CustomCursor::from_rgba(
                    image.rgba,
                    image.width,
                    image.height,
                    image.hotspot.0,
                    image.hotspot.1,
                );
                if let Ok(source) = source
                    && is_current
                    && let Some(active) = &self.active
                {
                    let cursor = event_loop.create_custom_cursor(source);
                    active.window.set_cursor_visible(true);
                    active.window.set_cursor(cursor);
                }
            }
            TabOutput::Message(TabToShell::OpenInNewTab { url, referrer }) => {
                if let Err(e) = self.open_tab(url, false, None, Some(referrer)) {
                    tracing::error!("open tab: {e}");
                }
            }
            // A form's new navigable is shown, as browsers show it.
            TabOutput::Message(TabToShell::OpenFormSubmission { url, post, referrer }) => {
                if let Err(e) = self.open_tab(url, true, post, Some(referrer)) {
                    tracing::error!("open tab: {e}");
                }
            }
            TabOutput::Message(TabToShell::CopyText { text }) => {
                if let Some(cb) = self.clipboard()
                    && let Err(e) = cb.set_text(text)
                {
                    tracing::warn!("clipboard write: {e}");
                }
            }
            TabOutput::Message(TabToShell::FindResult { current, total }) => {
                if is_current {
                    self.chrome.set_find_result(current, total);
                    if let Some(active) = &self.active {
                        active.window.request_redraw();
                    }
                }
            }
            TabOutput::Message(TabToShell::Caret { rect }) => {
                self.tabs[index].caret = rect;
                if is_current {
                    self.sync_ime();
                }
            }
            TabOutput::Message(TabToShell::FocusOut { .. }) => {
                // Past either end of the page's tab order: the address bar
                // is the chrome's one stop, in both directions.
                if is_current {
                    self.chrome.focus_address();
                    self.sync_ime();
                }
            }
            TabOutput::Message(TabToShell::Crashed { message }) => {
                // The tab thread goes on and shows its crash page; nothing
                // to do here but note it, and fail a screenshot run.
                tracing::error!(tab = id.0, "tab crashed: {message}");
                if self.options.screenshot.is_some() {
                    self.failure = Some(anyhow::anyhow!("tab crashed: {message}"));
                    event_loop.exit();
                }
            }
            TabOutput::Message(TabToShell::Closed) => {}
            TabOutput::Message(TabToShell::Console { level, text, source }) => {
                if is_current {
                    self.chrome.console_push(browser_chrome::ConsoleEntry { level, text: text.clone(), source: source.clone() });
                    if self.chrome.console_open()
                        && let Some(active) = &self.active
                    {
                        active.window.request_redraw();
                    }
                }
                let console = &mut self.tabs[index].console;
                if console.len() == CONSOLE_LIMIT {
                    console.pop_front();
                }
                console.push_back((level, text, source));
            }
            TabOutput::Message(TabToShell::ConsoleCleared) => {
                self.tabs[index].console.clear();
                if is_current {
                    self.chrome.console_clear();
                    if self.chrome.console_open()
                        && let Some(active) = &self.active
                    {
                        active.window.request_redraw();
                    }
                }
            }
            // Web pages and files go in the history; `about:`, `data:`
            // and the like do not.
            TabOutput::Message(TabToShell::Visited { url }) => {
                let typed = std::mem::take(&mut self.tabs[index].typed);
                if let Some(history) = &self.history
                    && matches!(url.scheme(), "http" | "https" | "file")
                {
                    history.visit(url.as_str(), None, typed);
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if let Some(deadline) = self.screenshot_deadline
            && now >= deadline
        {
            self.take_screenshot(event_loop);
        }
        // Animations and tooltips in the chrome.
        if self.chrome.tick(now)
            && let Some(active) = &self.active
        {
            active.window.request_redraw();
        }
        let next = [self.screenshot_deadline, self.chrome.next_wake()]
            .into_iter()
            .flatten()
            .min();
        event_loop.set_control_flow(match next {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => self.resize(size.width, size.height),
            WindowEvent::ScaleFactorChanged { .. } => {
                // winit follows this with a Resized carrying the new physical
                // size; the redraw there picks up the new scale factor.
                if let Some(active) = &self.active {
                    active.window.request_redraw();
                }
                self.send_viewport();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (mut dx, mut dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (-x * LINE_SCROLL_PX, -y * LINE_SCROLL_PX),
                    MouseScrollDelta::PixelDelta(p) => {
                        let scale = self.scale();
                        (-(p.x as f32) / scale, -(p.y as f32) / scale)
                    }
                };
                // Shift turns a vertical wheel into a horizontal scroll, as
                // Chrome and Firefox do on Windows and Linux.
                if self.modifiers.state().shift_key() && dx == 0.0 {
                    (dx, dy) = (dy, 0.0);
                }
                // Over the console panel the wheel scrolls its list.
                if let Some((x, y)) = self.cursor_pos
                    && self.chrome.console_wheel(x, y, dy)
                {
                    if let Some(active) = &self.active {
                        active.window.request_redraw();
                    }
                    return;
                }
                self.scroll(dx, dy);
            }
            WindowEvent::CursorMoved { position, .. } => {
                let scale = self.scale();
                let (x, y) = (position.x as f32 / scale, position.y as f32 / scale);
                self.cursor_pos = Some((x, y));
                let page_top = self.page_top();
                if self.chrome.contains(x, y) && !self.press_in_chrome && !self.press_on_page && self.pointer_on_page {
                    // Crossing from the page into the chrome.
                    self.send_to_current(ShellToTab::MouseLeave);
                    self.pointer_on_page = false;
                }
                if (self.chrome.contains(x, y) && !self.pointer_on_page) || self.press_in_chrome {
                    let cursor = self.chrome.mouse_move(x, y);
                    self.sync_console_layout();
                    let dirty = self.chrome.take_dirty();
                    if let Some(active) = &self.active {
                        active.window.set_cursor_visible(true);
                        active.window.set_cursor(cursor_icon(cursor));
                        if dirty {
                            active.window.request_redraw();
                        }
                    }
                } else {
                    if !self.pointer_on_page {
                        self.chrome.mouse_leave();
                        if let Some(active) = &self.active {
                            active.window.set_cursor(self.current_tab().map(|t| t.cursor).unwrap_or_default());
                        }
                    }
                    self.pointer_on_page = true;
                    self.send_to_current(ShellToTab::MouseMove { x, y: y - page_top });
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_pos = None;
                self.chrome.mouse_leave();
                if self.chrome.take_dirty()
                    && let Some(active) = &self.active
                {
                    active.window.request_redraw();
                }
                if self.pointer_on_page {
                    self.send_to_current(ShellToTab::MouseLeave);
                    self.pointer_on_page = false;
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some((x, y)) = self.cursor_pos {
                    let page_top = self.page_top();
                    let in_chrome = match state {
                        ElementState::Pressed => {
                            self.press_in_chrome = self.chrome.contains(x, y);
                            self.press_in_chrome
                        }
                        ElementState::Released => self.press_in_chrome,
                    };
                    if in_chrome {
                        let chrome_button = match button {
                            MouseButton::Left => PageButton::Left,
                            MouseButton::Right => PageButton::Right,
                            MouseButton::Middle => PageButton::Middle,
                            _ => PageButton::Other,
                        };
                        let actions = match state {
                            ElementState::Pressed => {
                                let shift = self.modifiers.state().shift_key();
                                self.chrome.mouse_down(x, y, chrome_button, shift)
                            }
                            ElementState::Released => {
                                self.press_in_chrome = false;
                                self.chrome.mouse_up(x, y, chrome_button)
                            }
                        };
                        self.handle_chrome_actions(actions, event_loop);
                    } else {
                        if state == ElementState::Pressed && self.chrome.has_focus() {
                            // A click on the page takes focus from the address bar.
                            self.chrome.blur();
                            self.sync_ime();
                        }
                        let button = match button {
                            MouseButton::Left => PageButton::Left,
                            MouseButton::Right => PageButton::Right,
                            MouseButton::Middle => PageButton::Middle,
                            _ => PageButton::Other,
                        };
                        if button == PageButton::Left {
                            self.press_on_page = state == ElementState::Pressed;
                        }
                        let y = y - page_top;
                        self.send_to_current(match state {
                            ElementState::Pressed => ShellToTab::MouseDown { x, y, button },
                            ElementState::Released => ShellToTab::MouseUp { x, y, button },
                        });
                    }
                }
            }
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m;
                let state = m.state();
                self.send_to_current(ShellToTab::Modifiers {
                    shift: state.shift_key(),
                    ctrl: state.control_key(),
                    alt: state.alt_key(),
                    meta: state.super_key(),
                });
            }
            // A release only matters to the page, for `keyup`; the chrome
            // and the shell's own shortcuts act on the press.
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Released => {
                let ctrl = self.modifiers.state().control_key();
                let shift = self.modifiers.state().shift_key();
                let alt = self.modifiers.state().alt_key();
                if !self.chrome.wants_keys()
                    && !(ctrl && matches!(event.logical_key, Key::Named(NamedKey::Tab)))
                    && let Some(key) = page_key(&event.logical_key, event.text.as_deref(), ctrl, alt, shift)
                {
                    let code = key_code_name(&event.physical_key);
                    self.send_to_current(ShellToTab::KeyUp { key, code, shift, ctrl, alt });
                }
            }
            WindowEvent::Ime(ime) => {
                if self.chrome.has_focus() {
                    match ime {
                        Ime::Preedit(text, cursor) => self.chrome.ime_preedit(&text, cursor),
                        Ime::Commit(text) => {
                            let actions = self.chrome.ime_commit(&text);
                            self.handle_chrome_actions(actions, event_loop);
                        }
                        Ime::Enabled | Ime::Disabled => {}
                    }
                } else {
                    // The page's focused text control composes.
                    match ime {
                        Ime::Preedit(text, cursor) => self.send_to_current(ShellToTab::ImePreedit { text, cursor }),
                        Ime::Commit(text) => self.send_to_current(ShellToTab::ImeCommit { text }),
                        Ime::Enabled | Ime::Disabled => {}
                    }
                }
                self.sync_ime();
            }
            WindowEvent::Focused(false) => {
                // Losing the window drops any press in progress and any menu.
                self.press_in_chrome = false;
                self.press_on_page = false;
                self.chrome.close_menu();
                if self.chrome.take_dirty()
                    && let Some(active) = &self.active
                {
                    active.window.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let ctrl = self.modifiers.state().control_key();
                let shift = self.modifiers.state().shift_key();
                let alt = self.modifiers.state().alt_key();
                // F12 and Ctrl+Shift+J open and close the developer
                // console wherever focus is, as in Chrome.
                let console_key = matches!(event.logical_key, Key::Named(NamedKey::F12))
                    || (ctrl && shift && matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("j")));
                if console_key {
                    self.toggle_console();
                    return;
                }
                // F3 steps through find matches wherever focus is.
                if matches!(event.logical_key, Key::Named(NamedKey::F3)) {
                    if self.chrome.find_open() {
                        self.send_to_current(ShellToTab::FindNext { forward: !shift });
                    }
                    return;
                }
                // The address bar, the find box or an open menu takes the
                // keyboard.
                if self.chrome.wants_keys() {
                    let key = match &event.logical_key {
                        Key::Named(NamedKey::Backspace) => Some(ChromeKey::Backspace),
                        Key::Named(NamedKey::Delete) => Some(ChromeKey::Delete),
                        Key::Named(NamedKey::ArrowLeft) => Some(ChromeKey::ArrowLeft),
                        Key::Named(NamedKey::ArrowRight) => Some(ChromeKey::ArrowRight),
                        Key::Named(NamedKey::Home) => Some(ChromeKey::Home),
                        Key::Named(NamedKey::End) => Some(ChromeKey::End),
                        Key::Named(NamedKey::Enter) => Some(ChromeKey::Enter),
                        Key::Named(NamedKey::Escape) => Some(ChromeKey::Escape),
                        Key::Named(NamedKey::Tab) => Some(ChromeKey::Tab),
                        Key::Named(NamedKey::ArrowUp) => Some(ChromeKey::ArrowUp),
                        Key::Named(NamedKey::ArrowDown) => Some(ChromeKey::ArrowDown),
                        Key::Character(c) if ctrl => Some(ChromeKey::Character(c.to_string())),
                        _ => event
                            .text
                            .as_ref()
                            .filter(|t| !ctrl && !alt && !t.chars().all(char::is_control))
                            .map(|t| ChromeKey::Character(t.to_string())),
                    };
                    if let Some(key) = key {
                        let actions = self.chrome.key(KeyInput { key, ctrl, shift, alt });
                        self.handle_chrome_actions(actions, event_loop);
                    }
                    return;
                }
                match &event.logical_key {
                    Key::Character(c) if ctrl && c.eq_ignore_ascii_case("l") => {
                        self.chrome.focus_address();
                        self.sync_ime();
                    }
                    Key::Named(NamedKey::F6) => {
                        self.chrome.focus_address();
                        self.sync_ime();
                    }
                    Key::Character(c) if ctrl && c.eq_ignore_ascii_case("c") => {
                        self.send_to_current(ShellToTab::Copy);
                    }
                    Key::Character(c) if ctrl && c.eq_ignore_ascii_case("f") => {
                        self.chrome.open_find();
                        self.sync_ime();
                    }
                    Key::Named(NamedKey::Escape) if self.chrome.find_open() => {
                        let actions = self.chrome.close_find();
                        self.handle_chrome_actions(actions, event_loop);
                    }
                    Key::Character(c) if ctrl && c.eq_ignore_ascii_case("a") => {
                        self.send_to_current(ShellToTab::SelectAll);
                    }
                    Key::Character(c) if ctrl && c.eq_ignore_ascii_case("x") => {
                        self.send_to_current(ShellToTab::Cut);
                    }
                    Key::Character(c) if ctrl && c.eq_ignore_ascii_case("v") => {
                        let text = self.clipboard().and_then(|cb| cb.get_text().ok());
                        if let Some(text) = text {
                            self.send_to_current(ShellToTab::Paste { text });
                        }
                    }
                    Key::Character(c) if ctrl && c.eq_ignore_ascii_case("t") => self.new_tab(),
                    Key::Character(c) if ctrl && c.eq_ignore_ascii_case("w") => {
                        self.close_tab(self.current, event_loop);
                    }
                    Key::Character(c) if ctrl && c.len() == 1 && c.as_bytes()[0].is_ascii_digit() => {
                        let n = usize::from(c.as_bytes()[0] - b'0');
                        if n >= 1 {
                            self.activate(n - 1);
                        }
                    }
                    Key::Named(NamedKey::Tab) if ctrl && !self.tabs.is_empty() => {
                        let count = self.tabs.len();
                        let next = if shift { (self.current + count - 1) % count } else { (self.current + 1) % count };
                        self.activate(next);
                    }
                    Key::Named(NamedKey::F5) => self.send_to_current(ShellToTab::Reload),
                    Key::Named(NamedKey::BrowserBack) => self.send_to_current(ShellToTab::GoBack),
                    Key::Named(NamedKey::BrowserForward) => self.send_to_current(ShellToTab::GoForward),
                    // Everything else is the page's: focus, editing, scrolling.
                    key => {
                        if let Some(key) = page_key(key, event.text.as_deref(), ctrl, alt, shift) {
                            let code = key_code_name(&event.physical_key);
                            self.send_to_current(ShellToTab::Key {
                                key,
                                code,
                                repeat: event.repeat,
                                shift,
                                ctrl,
                                alt,
                            });
                        }
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.render() {
                    self.failure = Some(e);
                    event_loop.exit();
                    return;
                }
                if self.options.smoke
                    && self.active.as_ref().is_some_and(|a| a.frames_rendered >= 1)
                {
                    tracing::info!("smoke frame rendered");
                    event_loop.exit();
                }
            }
            _ => {}
        }
    }
}

/// A tab's console messages as the panel takes them.
fn console_entries(tab: &Tab) -> Vec<browser_chrome::ConsoleEntry> {
    tab.console
        .iter()
        .map(|(level, text, source)| browser_chrome::ConsoleEntry {
            level: *level,
            text: text.clone(),
            source: source.clone(),
        })
        .collect()
}

/// The key the page gets for a key the chrome and the shell's shortcuts
/// did not take: the named keys it acts on, or the text a key produced
/// (not with Ctrl or Alt held, which are not text).
/// The window cursor for a page cursor (CSS `cursor` keywords map one to
/// one onto the platform cursors winit names; `none` keeps the default
/// icon and the pointer is hidden instead).
fn cursor_icon(cursor: PageCursor) -> CursorIcon {
    match cursor {
        PageCursor::Default | PageCursor::None => CursorIcon::Default,
        PageCursor::Pointer => CursorIcon::Pointer,
        PageCursor::Text => CursorIcon::Text,
        PageCursor::AllScroll => CursorIcon::AllScroll,
        PageCursor::ContextMenu => CursorIcon::ContextMenu,
        PageCursor::Help => CursorIcon::Help,
        PageCursor::Progress => CursorIcon::Progress,
        PageCursor::Wait => CursorIcon::Wait,
        PageCursor::Cell => CursorIcon::Cell,
        PageCursor::Crosshair => CursorIcon::Crosshair,
        PageCursor::VerticalText => CursorIcon::VerticalText,
        PageCursor::Alias => CursorIcon::Alias,
        PageCursor::Copy => CursorIcon::Copy,
        PageCursor::Move => CursorIcon::Move,
        PageCursor::NoDrop => CursorIcon::NoDrop,
        PageCursor::NotAllowed => CursorIcon::NotAllowed,
        PageCursor::Grab => CursorIcon::Grab,
        PageCursor::Grabbing => CursorIcon::Grabbing,
        PageCursor::EResize => CursorIcon::EResize,
        PageCursor::NResize => CursorIcon::NResize,
        PageCursor::NeResize => CursorIcon::NeResize,
        PageCursor::NwResize => CursorIcon::NwResize,
        PageCursor::SResize => CursorIcon::SResize,
        PageCursor::SeResize => CursorIcon::SeResize,
        PageCursor::SwResize => CursorIcon::SwResize,
        PageCursor::WResize => CursorIcon::WResize,
        PageCursor::EwResize => CursorIcon::EwResize,
        PageCursor::NsResize => CursorIcon::NsResize,
        PageCursor::NeswResize => CursorIcon::NeswResize,
        PageCursor::NwseResize => CursorIcon::NwseResize,
        PageCursor::ColResize => CursorIcon::ColResize,
        PageCursor::RowResize => CursorIcon::RowResize,
        PageCursor::ZoomIn => CursorIcon::ZoomIn,
        PageCursor::ZoomOut => CursorIcon::ZoomOut,
    }
}

fn page_key(key: &Key, text: Option<&str>, ctrl: bool, alt: bool, shift: bool) -> Option<PageKey> {
    match key {
        Key::Named(NamedKey::ContextMenu) => Some(PageKey::ContextMenu),
        Key::Named(NamedKey::F10) if shift => Some(PageKey::ContextMenu),
        Key::Named(NamedKey::Tab) => Some(PageKey::Tab),
        Key::Named(NamedKey::Enter) => Some(PageKey::Enter),
        Key::Named(NamedKey::Escape) => Some(PageKey::Escape),
        Key::Named(NamedKey::Space) => Some(PageKey::Space),
        Key::Named(NamedKey::Backspace) => Some(PageKey::Backspace),
        Key::Named(NamedKey::Delete) => Some(PageKey::Delete),
        Key::Named(NamedKey::ArrowLeft) => Some(PageKey::ArrowLeft),
        Key::Named(NamedKey::ArrowRight) => Some(PageKey::ArrowRight),
        Key::Named(NamedKey::ArrowUp) => Some(PageKey::ArrowUp),
        Key::Named(NamedKey::ArrowDown) => Some(PageKey::ArrowDown),
        Key::Named(NamedKey::Home) => Some(PageKey::Home),
        Key::Named(NamedKey::End) => Some(PageKey::End),
        Key::Named(NamedKey::PageUp) => Some(PageKey::PageUp),
        Key::Named(NamedKey::PageDown) => Some(PageKey::PageDown),
        _ => text
            .filter(|t| !ctrl && !alt && !t.chars().all(char::is_control))
            .map(|t| PageKey::Character(t.to_string())),
    }
}

/// `KeyboardEvent.code` of a physical key: winit names its key codes as
/// the DOM does (`KeyA`, `Digit1`, `Comma`, `ShiftLeft`, `Space`), on
/// every platform. Empty for a key winit cannot name.
fn key_code_name(key: &PhysicalKey) -> String {
    match key {
        PhysicalKey::Code(code) => format!("{code:?}"),
        PhysicalKey::Unidentified(_) => String::new(),
    }
}

/// Counts the heap for the timing log (`target: perf` lines).
#[global_allocator]
static ALLOC: browser_platform::CountingAlloc = browser_platform::CountingAlloc;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,wgpu_core=warn,wgpu_hal=warn,naga=warn".into()),
        )
        .init();

    let options = parse_args()?;
    // Pages' scrollbars as the system's: overlay ones where it hides
    // scrollbars not in use (read once; a change takes the next start).
    browser_tab::set_overlay_scrollbars(browser_platform::scrollbars_hide_automatically());
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .context("create event loop")?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let mut app = App::new(options, proxy);
    event_loop.run_app(&mut app).context("event loop")?;
    for tab in app.tabs.drain(..) {
        tab.handle.close();
    }
    match app.failure.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
