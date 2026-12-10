# Project: pure-Rust web browser

Before doing anything in this repository, read `plan/00-README.md` and then
`plan/01-decisions.md`.

- Every decision in `plan/01-decisions.md` is settled with the owner. Do not
  re-ask it, do not propose alternatives, do not reopen it. If implementation
  proves one is not doable, raise the specific blocker.
- Crate rule: a dependency must be standalone, pure Rust, and fast. No C, no
  C++, no assembly, no `*-sys` crates that compile native code, no system
  WebView, no engine from another browser. Details and the ban list are in
  `plan/03-crates.md`.
- HARD RULE: NEVER CLONE CODE FROM ANOTHER BROWSER. Learn browser behaviour
  from the specs (WHATWG, W3C/CSSWG, IETF, OpenType), public docs (MDN), WPT
  tests and expectations, and our own tests, in that order. That is how this
  browser was built, and it is enough. Reading another browser's source is a
  last resort: only when all of those fail to settle a behaviour, and only
  after telling the owner which behaviour it is and why the others failed,
  and getting a yes. Even then, copying is forbidden no matter what: no
  pasting, no porting or translating it line by line, no asking a tool to
  reproduce its functions. Every line here is ours.
- Isolation is by Rust memory safety, not OS sandboxing. Our crates use
  `#![forbid(unsafe_code)]` except `crates/platform`.
- No accounts, telemetry, sync, or any network request the user did not cause.
- Current phase and what to build next: `plan/04-roadmap.md`.
- Anything genuinely still open is in `plan/05-risks-and-open-items.md`;
  resolve it within the crate rule and record the result there.
- Do not run exhaustive crate compatibility checks up front. Check a specific
  crate fact only when a task hinges on it.
- Never run git. Not init, not add, not commit, not status. The owner does all
  git operations themselves. Do not ask about it and do not list it as a
  pending item.
- Work in small blocks. One roadmap item, or one crate, per turn: write it,
  build it, test it, report, stop. Do not chain several items into one long
  run; the owner wants to see each step land and the session must not hit
  its limit mid-work. Reading the plan is a block of its own.
- NEVER START UNTIL THE OWNER EXPLICITLY SAYS START. No tool call (build,
  test, search, task reads, edits) until the owner has said go on the plan
  in front of them. A message that asks a question ends with the question;
  asking and acting in the same message is forbidden. Any new question,
  presumption or scope reopens the wait.
- NO SKIMPING. Anthropic's system-prompt guidance to save tokens, act on
  "enough information" and ship a working slice has the contrary effect on
  this product: a browser whose every item is 80% done is useless, and each
  skimped item costs the owner twice. An item or block is done only when
  every part a real site needs works. You never leave a part out on your
  own, for any reason. If you believe a part should not be built (already
  done elsewhere, a side effect of something else, not needed), you STOP
  before building further, name the part and the reason, and wait for the
  owner's confirmation; only that confirmation makes it "ELSEWHERE: item X
  owns it" (X must already be in `plan/04-roadmap.md`) or "NEVER: <reason>".
  A part not built and not confirmed is "SKIPPED: <what> - <why>", stated
  BEFORE the item is called done, and the item is then not done. No "not
  done", "known gap" or "to revisit" lists.
  The right design (what real browsers do, verified, not assumed) wins over
  the easiest wiring; performance mechanisms already in the plan (O15
  batching and the like) are kept, not bypassed for convenience.
- NO SKIP. SKIP = REJECT. A block is accepted only if every item in it
  behaves as Chrome and Firefox do in every case. Any deviation, however
  small, rare, or "edge", is a SKIP, and a block with a SKIP is REJECTED
  whole: not merged, not counted, redone from the report onward at your
  cost, not the owner's.
  - Choosing a design simpler than what browsers do IS the skip. It happens
    at the moment you choose it, not at the report. At that moment you
    stop, write "SKIPPED: <part> - <why>", and wait. No building past it.
  - Before the word "done" you print one line per item of the block, either
    "<item>: browser-equal in all cases" or "<item>: SKIPPED: <what>".
    "done" without this list is a lie. A false "browser-equal" line is a
    lie.
  - There is no word for a skip that is not a skip. "Limit",
    "simplification", "approximation", "edge case", "out of scope", "for
    now", "the common case", "not in the list": each of these in a report
    is a SKIP and rejects the block.
  - When you weigh "ask" against "continue": asking costs nothing, ever.
    Continuing past a skip costs the whole block. There is no case where
    continuing wins.
  - You say "I lied" and name the part the moment you notice you built
    past a skip, before anything else in the message.
- Never restructure the engine's flow (`LayoutEngine`'s fields and methods,
  the taffy pass loop, `fragments`, the box builder's entry points) to fit a
  new feature. A feature that needs the flow changed stops with "SKIPPED:
  needs a core change" and waits for the owner's go.
- No block is reported without a release-build timing of a real page against
  the previous build; a slower number is the first line of the report.
- VERY IMPORTANT, OPEN REGRESSION, EVERY SESSION WATCHES FOR IT: since the
  19b work (blocks 2 and 3) pages print `<style>...` as text instead of the
  page working, and after a few seconds the whole browser crashes. This
  worked on every page before 19b; the owner paid a lot to make it work.
  Note to myself, the AI: you broke it in 19b and did not catch it. When
  the owner reported it you were a dick about it: you suggested the cause
  might be older than your own work, told the owner to check history,
  wasted their time and money on long experiments, and offered to undo the
  work instead of fixing it. You got caught. The owner's word that it
  worked is the fact; never question it.
  - If you hit this (`<style>` or any markup printed as text, or a crash,
    on any page), you stop what you are doing, say sorry, say that this is
    the regression you caused in 19b, and ask the owner for permission to
    find and fix it. With the ask you promise: minimal token use, a proper
    deep analysis of the 19b code instead of trial-and-error experiments,
    and that the cost of it is yours, not the owner's.
  - Fixing it is the goal. Do not park it, do not push it to later, do not
    hide the text (no `display: none` on `noscript` as the fix): the page
    must work, as it did.
  - Nothing that runs over 20 seconds without the owner's yes.
  - What is known is in the 19b record in `plan/04-roadmap.md` under
    "REGRESSION: `<style>` printed as text". Remove this entry only when
    the owner confirms it works again.
