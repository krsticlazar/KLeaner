use super::{Env, Origin, Root, RootKind, store};

/// Claude Code may have run with another environment, so `Origin::Default` is only a candidate.
// shortcut: Windows folder name only; add `claude-<uid>` if KLeaner supports other systems.
pub(super) fn temp_root(env: Env) -> Root {
    let configured = store::var(env, "CLAUDE_CODE_TMPDIR").map(|path| (Origin::Environment, path));
    let system = || {
        let path = store::var(env, "TEMP").or_else(|| store::var(env, "TMP"))?;
        Some((Origin::Default, path))
    };
    match configured.or_else(system) {
        Some((origin, path)) => store::root(RootKind::ClaudeTemp, origin, path.join("claude")),
        None => store::unknown(
            RootKind::ClaudeTemp,
            Origin::Default,
            "the temp folder is not set",
        ),
    }
}
