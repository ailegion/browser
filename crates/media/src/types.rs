//! Which media types the engine takes: `MediaSource.isTypeSupported`,
//! `addSourceBuffer`, `changeType` and `canPlayType` all ask here.

/// A container the byte stream parsers know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// ISO BMFF (`video/mp4`, `audio/mp4`).
    Mp4,
}

/// A parsed media type: its container and the codecs it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaType {
    pub container: Container,
    /// `video/...` (false: `audio/...`).
    pub video: bool,
    /// The `codecs` parameter's entries, trimmed; empty when absent.
    pub codecs: Vec<String>,
}

/// Parse a MIME type with its `codecs` parameter. `None` for a type the
/// engine has no parser for or a codec it has no decoder for.
pub fn parse(mime: &str) -> Option<MediaType> {
    let mut parts = mime.split(';');
    let essence = parts.next()?.trim().to_ascii_lowercase();
    let (container, video) = match essence.as_str() {
        "video/mp4" => (Container::Mp4, true),
        "audio/mp4" => (Container::Mp4, false),
        _ => return None,
    };
    let mut codecs = Vec::new();
    for param in parts {
        let Some((name, value)) = param.split_once('=') else { continue };
        if !name.trim().eq_ignore_ascii_case("codecs") {
            continue;
        }
        let value = value.trim();
        let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
        for codec in value.split(',') {
            let codec = codec.trim();
            if codec.is_empty() {
                return None;
            }
            codecs.push(codec.to_owned());
        }
    }
    for codec in &codecs {
        match codec_kind(codec)? {
            CodecKind::Video if !video => return None,
            _ => {}
        }
    }
    Some(MediaType { container, video, codecs })
}

/// True when [`parse`] takes the type.
pub fn supported(mime: &str) -> bool {
    parse(mime).is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodecKind {
    Video,
    Audio,
}

/// The kind of a codec string of an MP4 type, `None` when not decodable:
/// H.264 (`avc1.PPCCLL`, `avc3.PPCCLL`: Baseline, Main, Extended, High)
/// and AAC (`mp4a.40.2` LC, `mp4a.40.5` HE, `mp4a.40.29` HE v2,
/// `mp4a.67` MPEG-2 LC).
fn codec_kind(codec: &str) -> Option<CodecKind> {
    let lower = codec.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("avc1.").or_else(|| lower.strip_prefix("avc3.")) {
        if rest.len() != 6 || !rest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let profile = u8::from_str_radix(&rest[..2], 16).ok()?;
        return matches!(profile, 0x42 | 0x4D | 0x58 | 0x64).then_some(CodecKind::Video);
    }
    matches!(lower.as_str(), "mp4a.40.2" | "mp4a.40.02" | "mp4a.40.5" | "mp4a.40.05" | "mp4a.40.29" | "mp4a.67").then_some(CodecKind::Audio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_and_codecs() {
        assert!(supported("video/mp4"));
        assert!(supported("video/mp4; codecs=\"avc1.640028\""));
        assert!(supported("video/mp4; codecs=\"avc1.4d401f, mp4a.40.2\""));
        assert!(supported("audio/mp4; codecs=\"mp4a.40.2\""));
        assert!(supported("AUDIO/MP4;codecs=mp4a.40.5"));
        assert!(!supported("audio/mp4; codecs=\"avc1.640028\""));
        assert!(!supported("video/mp4; codecs=\"av01.0.08M.08\""));
        assert!(!supported("video/mp4; codecs=\"vp09.00.40.08\""));
        assert!(!supported("video/mp4; codecs=\"avc1.6400\""));
        assert!(!supported("video/mp4; codecs=\"\""));
        assert!(!supported("video/webm; codecs=\"vp9\""));
        assert!(!supported("audio/webm; codecs=\"opus\""));
        assert!(!supported(""));
        let t = parse("video/mp4; codecs=\"avc1.640028, mp4a.40.2\"").expect("type");
        assert_eq!(t.codecs, ["avc1.640028", "mp4a.40.2"]);
        assert!(t.video);
    }
}
