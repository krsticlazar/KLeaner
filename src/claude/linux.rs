use super::{Env, Origin, PathBuf, Root, RootKind, store};

fn temp_path(env: Env) -> (Origin, PathBuf) {
    let (origin, base) = match store::var(env, "CLAUDE_CODE_TMPDIR") {
        Some(path) => (Origin::Environment, path),
        None => (
            Origin::Default,
            store::var(env, "TMPDIR").unwrap_or_else(|| "/tmp".into()),
        ),
    };
    let uid = rustix::process::getuid().as_raw();
    (origin, base.join(format!("claude-{uid}")))
}

pub(super) fn temp_root(env: Env) -> Root {
    let (origin, path) = temp_path(env);
    store::root(RootKind::ClaudeTemp, origin, path)
}

#[test]
fn default_temp_path_is_computed_without_opening_it() {
    let uid = rustix::process::getuid().as_raw();
    let env = store::tests::env(&[]);
    assert_eq!(
        temp_path(&env),
        (Origin::Default, PathBuf::from(format!("/tmp/claude-{uid}")))
    );
}
