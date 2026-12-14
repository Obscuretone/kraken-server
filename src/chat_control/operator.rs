//! This recovery action is local to the workspace owner's account. No remote
//! chat command can override another frontend's controller assignment.
use super::{Assignment, Store, control_directory};
use crate::desktop_bridge::{Operation, Reply, call};
use crate::engine::{CodexCatalogHandoff, ThreadQuery};
use serde::Serialize;
use std::{fs, io, path::Path};

#[derive(Serialize)]
struct AssignedChat {
    thread: String,
    title: String,
    controller: Assignment,
    local: bool,
}

pub fn administer_chats(workspace: &Path, socket: &Path, args: &[String]) -> io::Result<()> {
    let target = match args {
        [action] if action == "list" => None,
        [action, thread, revision]
            if action == "disown" && crate::claude_store::is_uuid(revision) =>
        {
            Some((thread, revision))
        }
        _ => {
            return Err(io::Error::other(
                "Use chat-devices WORKSPACE SOCKET list | disown THREAD REVISION",
            ));
        }
    };
    if !workspace.is_absolute() || !socket.is_absolute() {
        return Err(io::Error::other(
            "Use absolute workspace and owner socket paths.",
        ));
    }
    let workspace = workspace.canonicalize()?;
    let profile = crate::engine::codex_profile(&workspace)
        .ok_or_else(|| io::Error::other("The owner profile is unavailable."))?;
    let Reply::Hello { engine } = call(
        socket,
        Operation::OwnerHello {
            workspace: workspace.clone(),
        },
    )?
    else {
        return Err(io::Error::other("The workspace owner must be online."));
    };
    let mut results = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for archived in [false, true] {
        let mut cursor = None;
        loop {
            let query = ThreadQuery {
                workspace: workspace.clone(),
                cursor: cursor.clone(),
                archived,
                search: String::new(),
                pinned_only: false,
            };
            let Reply::Catalog { page } = call(
                socket,
                Operation::Catalog {
                    engine: engine.clone(),
                    query,
                },
            )?
            else {
                return Err(io::Error::other("The chat catalog is unavailable."));
            };
            for row in page.rows {
                if target.is_some_and(|(thread, _)| *thread != row.id)
                    || !seen.insert(row.id.clone())
                {
                    continue;
                }
                let Ok(dir) = control_directory(&row.id) else {
                    continue;
                };
                if !profile
                    .join(".kraken-chat-control")
                    .join(dir)
                    .join("assignment")
                    .try_exists()?
                {
                    continue;
                }
                let store = Store::lock(&profile, &row.id)?;
                let Some(controller) = store.read()? else {
                    continue;
                };
                let local = matches!(
                    page.codex_handoffs
                        .get(&row.id)
                        .copied()
                        .or(row.codex_handoff),
                    Some(CodexCatalogHandoff::Local) | None
                );
                if let Some((_, revision)) = target {
                    if !local {
                        return Err(io::Error::other(
                            "Use the current execution owner after the move completes.",
                        ));
                    }
                    if controller.revision != *revision {
                        return Err(io::Error::other(
                            "The controller changed. List the chat again.",
                        ));
                    }
                    // Keep the lock through directory sync. Neither provider history nor
                    // execution fences are touched. Device grants are managed separately.
                    fs::remove_file(store.path.join("assignment"))?;
                    store.directory.sync_all()?;
                    println!(
                        "Cleared the chat assignment. Execution stayed on its owner. Use devices disown to revoke access."
                    );
                    return Ok(());
                }
                results.push(AssignedChat {
                    thread: row.id,
                    title: row.title,
                    controller,
                    local,
                });
            }
            if page.next.is_none() {
                break;
            }
            if page.next == cursor {
                return Err(io::Error::other("The chat catalog did not advance."));
            }
            cursor = page.next;
        }
    }
    if target.is_some() {
        return Err(io::Error::other(
            "No matching assigned chat in this workspace. List the chat again.",
        ));
    }
    println!("{}", serde_json::to_string_pretty(&results)?);
    Ok(())
}
