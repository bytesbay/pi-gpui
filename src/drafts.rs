//! Unsent text of the message field, per session (`drafts.json` in the app
//! data folder), so it is still there after closing the session or the app.
//!
//! The file is a list with the oldest draft first:
//! `[{"session": "/….jsonl", "text": "…", "attachments": […]}]`.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gpui::{App, Global, SharedString};
use serde_json::{Value, json};

use crate::attachments::{Attachment, AttachmentKind};
use crate::sessions;

/// Changes are written at most this often while the user types.
const SAVE_INTERVAL: Duration = Duration::from_millis(400);
/// Past this many, the draft that was edited longest ago goes.
const MAX_DRAFTS: usize = 200;

/// What the message field holds: its text, and the files behind the
/// `[label]` chips in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Draft {
    pub text: SharedString,
    pub attachments: Vec<Attachment>,
}

/// Drafts by session file, the one edited last at the end.
type Drafts = Vec<(PathBuf, Draft)>;

struct DraftStore {
    path: Option<PathBuf>,
    drafts: Drafts,
    /// Counts the changes to `drafts`.
    revision: u64,
    /// The save loop runs; it picks up later changes by itself.
    saving: bool,
    /// The newest revision in the file. Locked while the file is written, so
    /// a slow write never replaces the one made on quit.
    written: Arc<Mutex<u64>>,
}

impl Global for DraftStore {}

/// Loads the drafts, and saves the last changes when the app quits.
pub fn init(cx: &mut App) {
    let path = sessions::app_data_directory().map(|directory| directory.join("drafts.json"));
    cx.set_global(DraftStore {
        drafts: path.as_deref().map(load).unwrap_or_default(),
        path,
        revision: 0,
        saving: false,
        written: Arc::new(Mutex::new(0)),
    });
    // gpui waits up to 100 ms for this, which covers quitting from the menu,
    // closing the last window and restarting for an update.
    cx.on_app_quit(|cx| {
        let save = cx.global::<DraftStore>().save();
        cx.background_executor().spawn(async move { save() })
    })
    .detach();
}

pub fn get(session: &Path, cx: &App) -> Option<Draft> {
    let store = cx.global::<DraftStore>();
    let (_, draft) = store.drafts.iter().find(|(file, _)| file == session)?;
    Some(draft.clone())
}

/// Keeps `draft` for `session`; an empty one removes what was kept.
pub fn set(session: &Path, draft: Draft, cx: &mut App) {
    let store = cx.global_mut::<DraftStore>();
    if !put(&mut store.drafts, session, draft) {
        return;
    }
    store.revision += 1;
    if std::mem::replace(&mut store.saving, true) {
        return;
    }
    cx.spawn(async move |cx| {
        let mut saved = 0;
        loop {
            cx.background_executor().timer(SAVE_INTERVAL).await;
            let save = cx.update_global(|store: &mut DraftStore, _| {
                store.saving = store.revision != saved;
                saved = store.revision;
                store.saving.then(|| store.save())
            });
            let Ok(Some(save)) = save else {
                break;
            };
            cx.background_executor().spawn(async move { save() }).await;
        }
    })
    .detach();
}

pub fn remove(session: &Path, cx: &mut App) {
    set(session, Draft::default(), cx);
}

impl DraftStore {
    /// Writes the drafts as they are now; to be run off the UI thread.
    fn save(&self) -> impl FnOnce() + Send + use<> {
        let path = self.path.clone();
        let drafts = self.drafts.clone();
        let revision = self.revision;
        let written = self.written.clone();
        move || {
            let Some(path) = path else {
                return;
            };
            if let Err(error) = write_revision(&path, &drafts, revision, &written) {
                eprintln!("pi-gpui: could not save {}: {error}", path.display());
            }
        }
    }
}

/// Puts a draft at the end of the list. `false` when nothing changed.
fn put(drafts: &mut Drafts, session: &Path, draft: Draft) -> bool {
    let position = drafts.iter().position(|(file, _)| file == session);
    if draft.text.trim().is_empty() {
        return position.map(|position| drafts.remove(position)).is_some();
    }
    if let Some(position) = position {
        if drafts[position].1 == draft {
            return false;
        }
        drafts.remove(position);
    }
    drafts.push((session.to_path_buf(), draft));
    if drafts.len() > MAX_DRAFTS {
        drafts.remove(0);
    }
    true
}

/// Does nothing when the file already has this revision or a newer one.
fn write_revision(
    path: &Path,
    drafts: &Drafts,
    revision: u64,
    written: &Mutex<u64>,
) -> Result<(), String> {
    let mut written = written.lock().unwrap_or_else(PoisonError::into_inner);
    if *written >= revision {
        return Ok(());
    }
    write(path, drafts)?;
    *written = revision;
    Ok(())
}

fn write(path: &Path, drafts: &Drafts) -> Result<(), String> {
    let contents = Value::from_iter(drafts.iter().map(|(session, draft)| {
        json!({
            "session": session.to_string_lossy(),
            "text": draft.text.as_ref(),
            "attachments": draft.attachments.iter().map(|attachment| json!({
                "label": attachment.label,
                "path": attachment.path.to_string_lossy(),
                "image": attachment.kind == AttachmentKind::Image,
            })).collect::<Vec<_>>(),
        })
    }));
    let contents = serde_json::to_vec_pretty(&contents).map_err(|error| error.to_string())?;
    let directory = path.parent().ok_or("no parent folder")?;
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let temporary = path.with_extension("json.tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    // Text nobody has sent yet is for the user's eyes only.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(&temporary)
        .and_then(|mut file| file.write_all(&contents))
        .and_then(|()| fs::rename(&temporary, path))
        .map_err(|error| error.to_string())
}

fn load(path: &Path) -> Drafts {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    let saved: Value = match serde_json::from_slice(&bytes) {
        Ok(saved) => saved,
        Err(error) => {
            eprintln!("pi-gpui: ignoring unreadable {}: {error}", path.display());
            return Vec::new();
        }
    };
    let mut drafts = Vec::new();
    for entry in saved.as_array().into_iter().flatten() {
        let (Some(session), Some(text)) = (entry["session"].as_str(), entry["text"].as_str())
        else {
            continue;
        };
        let attachments = entry["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|attachment| {
                Some(Attachment {
                    label: attachment["label"].as_str()?.to_string(),
                    path: PathBuf::from(attachment["path"].as_str()?),
                    kind: if attachment["image"].as_bool() == Some(true) {
                        AttachmentKind::Image
                    } else {
                        AttachmentKind::File
                    },
                })
            })
            .collect();
        let draft = Draft {
            text: text.to_string().into(),
            attachments,
        };
        put(&mut drafts, Path::new(session), draft);
    }
    drafts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(text: &str) -> Draft {
        Draft {
            text: text.to_string().into(),
            attachments: Vec::new(),
        }
    }

    fn temporary_file(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("pi-gpui-drafts-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        directory.join("drafts.json")
    }

    #[test]
    fn drafts_round_trip_with_their_attachments() {
        let path = temporary_file("round-trip");
        assert!(load(&path).is_empty());

        let mut with_chips = draft("why is [Image 1] cut off?\nsee [notes.txt]");
        with_chips.attachments = vec![
            Attachment {
                label: "Image 1".into(),
                path: "/tmp/pi-clipboard-1.png".into(),
                kind: AttachmentKind::Image,
            },
            Attachment {
                label: "notes.txt".into(),
                path: "/tmp/pi-gpui-attachments/1/notes.txt".into(),
                kind: AttachmentKind::File,
            },
        ];
        let drafts = vec![
            ("/s/z.jsonl".into(), draft("older")),
            ("/s/a.jsonl".into(), with_chips),
        ];
        write(&path, &drafts).unwrap();
        assert_eq!(load(&path), drafts);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        fs::write(&path, b"{not valid json").unwrap();
        assert!(load(&path).is_empty());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn blank_text_removes_the_draft() {
        let mut drafts = Vec::new();
        let session = Path::new("/s/a.jsonl");
        assert!(!put(&mut drafts, session, draft("")));
        assert!(put(&mut drafts, session, draft("hello")));
        assert!(!put(&mut drafts, session, draft("hello")));
        assert!(put(&mut drafts, session, draft("  \n")));
        assert!(drafts.is_empty());
    }

    #[test]
    fn the_draft_edited_longest_ago_makes_room() {
        let mut drafts = Vec::new();
        // Names in reverse order: the alphabet must not decide who goes.
        let session = |index: usize| PathBuf::from(format!("/s/{:03}.jsonl", 999 - index));
        for index in 0..MAX_DRAFTS {
            put(&mut drafts, &session(index), draft("text"));
        }
        put(&mut drafts, &session(0), draft("edited again"));
        put(&mut drafts, &session(MAX_DRAFTS), draft("new"));
        assert_eq!(drafts.len(), MAX_DRAFTS);
        assert!(drafts.iter().all(|(file, _)| *file != session(1)));
        assert!(drafts.iter().any(|(file, _)| *file == session(0)));
        assert_eq!(drafts.last().unwrap().0, session(MAX_DRAFTS));
    }

    #[test]
    fn a_late_write_does_not_replace_a_newer_one() {
        let path = temporary_file("late-write");
        let written = Mutex::new(0);
        let older = vec![("/s/a.jsonl".into(), draft("hel"))];
        let newer = vec![("/s/a.jsonl".into(), draft("hello"))];
        write_revision(&path, &newer, 2, &written).unwrap();
        write_revision(&path, &older, 1, &written).unwrap();
        assert_eq!(load(&path), newer);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
