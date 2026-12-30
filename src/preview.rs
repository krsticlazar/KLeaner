//! `--plan`: what an action would do, as text. It ends with the plan: nothing here can confirm one,
//! and only a confirmed plan can be carried out.

use crate::{
    dump::connect_output,
    inventory::{self, Cache},
    model::Provider,
    plan::{self, Acknowledgement, Method, Plan, Request, Role, check_paths},
    proc::Processes,
    run::{Program, find, neutral_folder},
};
use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    path::Path,
};

const USAGE: &str = "\
KLeaner prints a plan; it archives and deletes nothing. Usage:
  kleaner --plan claude delete SESSION-ID...
  kleaner --plan claude delete-project FOLDER
  kleaner --plan codex delete|archive|unarchive SESSION-ID...
  kleaner --plan codex delete-project FOLDER
  kleaner --plan claude|codex clean-orphans SESSION-ID...
The preview of a purge is only in the app.
";

pub fn run(arguments: impl Iterator<Item = OsString>) -> io::Result<()> {
    connect_output()?;
    let arguments: Option<Vec<String>> = arguments.map(|a| a.into_string().ok()).collect();
    let plan = arguments.as_deref().and_then(make);
    let text = plan.as_deref().unwrap_or(USAGE);
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    plan.map(drop)
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

/// `None` if the arguments are not understood.
fn make(arguments: &[String]) -> Option<String> {
    let [flag, provider, action, items @ ..] = arguments else {
        return None;
    };
    let provider = match provider.as_str() {
        "claude" => Provider::Claude,
        "codex" => Provider::Codex,
        _ => return None,
    };
    let request = match (action.as_str(), items) {
        ("delete-project", [folder]) => Request::DeleteProject(Path::new(folder)),
        ("clean-orphans", [_, ..]) => Request::CleanOrphans(items),
        ("delete", [_, ..]) => Request::Delete(items),
        ("archive", [_, ..]) => Request::Archive(items),
        ("unarchive", [_, ..]) => Request::Unarchive(items),
        _ => return None,
    };
    if flag != "--plan" {
        return None;
    }
    let data = inventory::collect_one(
        &|name| env::var_os(name),
        provider,
        &mut Cache::default(),
        Processes::read,
    );
    // A preview only asks for the version.
    let program = find(provider, &neutral_folder()).ok();
    let version = program.as_ref().and_then(|program| program.version);
    let plan = plan::plan(&data, version, &request, &check_paths);
    Some(describe(&plan, program))
}

fn describe(plan: &Plan, _program: Option<Program>) -> String {
    let mut out = String::new();
    // A path can hold codes that control a terminal, and also line breaks.
    let mut line = |text: String| {
        out.push_str(&text.replace(char::is_control, "\u{fffd}"));
        out.push('\n');
    };
    line(
        "KLeaner plan. Nothing was archived or deleted. Sizes are estimates: file lengths, not space on disk."
            .into(),
    );
    #[cfg(target_os = "linux")]
    if let Some(program) = _program {
        line(format!("program: {}", program.path.display()));
    }
    for note in &plan.notes {
        line(format!("note: {note}"));
    }
    for warning in &plan.warnings {
        line(format!("warning: {warning}"));
    }
    for acknowledgement in &plan.acknowledgements {
        let needed = match acknowledgement {
            Acknowledgement::NewerVersion => "the newer version",
            Acknowledgement::ProjectPurge => "that a purge removes more than sessions",
        };
        line(format!("must be accepted: {needed}"));
    }
    if let Some(batch) = &plan.batch {
        if plan.large_batch() {
            line("must be accepted: the size of the batch".into());
        }
        for project in &batch.projects {
            line(format!(
                "project {}: {} selected of {}, {} hidden, {} additional, {} dependent, {} bytes",
                project.path.display(),
                project.selected.len(),
                project.total.len(),
                project.hidden.len(),
                project.additional.len(),
                project.dependencies.len(),
                project.bytes
            ));
            for path in &project.storage {
                line(format!("  storage: {}", path.display()));
            }
            if let Some(count) = project.prompt_count {
                line(format!("  reviewed prompt records: {count}"));
            }
            for reason in &project.native_blocks {
                line(format!("  native purge: {}", reason.detail));
            }
        }
    }
    for operation in &plan.operations {
        line(String::new());
        line(format!("operation: {}", operation.subject));
        for session in &operation.sessions {
            let role = match session.role {
                Role::Session => "session",
                Role::Subagent => "subagent",
                Role::SideChat => "side chat",
            };
            let project = session.project.as_deref().map(Path::display);
            let project = project.map_or("unknown".into(), |path| path.to_string());
            let (id, size) = (&session.id, session.size);
            line(format!("  {role}: {id}, {size} bytes, project {project}"));
        }
        match &operation.method {
            Method::CleanOrphan => line("  Separate cleanup of the reviewed orphan records".into()),
            #[cfg(target_os = "linux")]
            Method::PruneStorage | Method::RestrictedMemory => {
                line("  Remove only the reviewed storage entries".into())
            }
            #[cfg(target_os = "linux")]
            Method::FinishReviewed => {
                line("  Finish the reviewed cleanup for deleted sessions".into())
            }
            Method::DeleteFiles => {
                line("  KLeaner deletes these files, then the empty folders".into());
            }
            Method::Run(commands) => {
                for command in commands {
                    line(format!("  command: {}", command.join(" ")));
                }
            }
            Method::Purge { command, .. } => line(format!("  command: {}", command.join(" "))),
        }
        for planned in &operation.files {
            let file = &planned.file;
            line(format!(
                "  file: {}, {} bytes",
                file.path.display(),
                file.size
            ));
        }
        for folder in &operation.folders {
            line(format!("  folder: {}", folder.path.display()));
        }
        if let Some(deferred) = &operation.deferred_results {
            for path in deferred
                .files
                .iter()
                .map(|file| &file.file.path)
                .chain(deferred.folders.iter().map(|folder| &folder.path))
            {
                line(format!(
                    "  after selected consumers are gone: {}",
                    path.display()
                ));
            }
        }
        #[cfg(target_os = "linux")]
        for entry in &operation.claude_cleanup {
            line(format!("  exact cleanup: {}", entry.path.display()));
        }
        line(format!("  memory: {}", operation.memory));
        for change in &operation.shared_changes {
            line(format!("  also: {change}"));
        }
        for kept in &operation.kept {
            if operation
                .deferred_results
                .as_ref()
                .is_some_and(|d| d.includes_folder(&kept.path))
            {
                continue;
            }
            line(format!("  kept: {}, {}", kept.path.display(), kept.reason));
        }
        for leftover in &operation.exclusions {
            line(format!("  leftover: {leftover}"));
        }
        line(format!("  space: {} bytes", operation.reclaimed));
    }
    line(String::new());
    for blocked in &plan.blocked {
        line(format!(
            "blocked: {}: {}",
            blocked.subject,
            crate::plan::explain_blocks(&blocked.reasons)
        ));
    }
    line(format!(
        "total: {} operations, {} blocked, {} bytes",
        plan.operations.len(),
        plan.blocked.len(),
        plan.reclaimed()
    ));
    out
}
