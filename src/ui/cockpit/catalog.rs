use crate::session::{
    history::{open_private, read_json, visible_text},
    private, valid_id,
};
use llm_api::Result;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub const THEMES: &[(&str, &[&str])] = &[
    (
        "Interfaces",
        &["tui", "ui", "interface", "dreamcoder", "mobile", "sidebar"],
    ),
    (
        "Organization",
        &[
            "themes",
            "taxonomy",
            "semantic",
            "inbox",
            "history",
            "transcripts",
        ],
    ),
    (
        "Permissions",
        &[
            "permissions",
            "privacy",
            "approval",
            "approve",
            "broker",
            "sandbox",
        ],
    ),
    (
        "Run control",
        &[
            "queue",
            "queued",
            "steering",
            "interrupt",
            "cancellation",
            "quota",
            "checkout",
        ],
    ),
    (
        "Engineering",
        &[
            "codebase", "refactor", "tests", "build", "clippy", "ci", "reload",
        ],
    ),
];

pub struct Message {
    pub role: String,
    pub text: String,
    pub folded: String,
}

pub struct Snapshot {
    pub title: String,
    pub workspace: String,
    pub model: String,
    pub messages: Vec<Message>,
    pub themes: Vec<Vec<&'static str>>,
}

impl Snapshot {
    fn parse(data: Value) -> Result<Self> {
        let request = &data["request"];
        if data["version"] != 1 {
            return Err("unsupported snapshot".into());
        }
        let workspace = data["workspace"]
            .as_str()
            .ok_or("missing workspace")?
            .to_owned();
        let messages: Vec<_> = request["messages"]
            .as_array()
            .ok_or("missing messages")?
            .iter()
            .filter_map(visible_text)
            .map(|(role, raw)| {
                let text = crate::ui::display(&raw).replace('\t', "    ");
                Message {
                    role: role.into(),
                    folded: raw.to_lowercase(),
                    text,
                }
            })
            .collect();
        let user_text: Vec<_> = messages
            .iter()
            .filter(|m| m.role == "user" && !m.text.starts_with("Previous turn was interrupted."))
            .collect();
        let original = user_text
            .iter()
            .filter(|m| !m.text.starts_with("[Compacted conversation:"))
            .copied()
            .collect::<Vec<_>>();
        let title = original
            .first()
            .and_then(|m| m.text.lines().find(|s| !s.trim().is_empty()))
            .map_or("Untitled conversation", str::trim)
            .chars()
            .take(180)
            .collect();
        let themes = THEMES
            .iter()
            .map(|(_, terms)| {
                terms
                    .iter()
                    .copied()
                    .filter(|term| {
                        original.iter().any(|m| {
                            m.folded
                                .split(|c: char| !c.is_alphanumeric())
                                .any(|word| word == *term)
                        })
                    })
                    .collect()
            })
            .collect();
        Ok(Self {
            title,
            workspace,
            model: request["model"].as_str().unwrap_or("Unknown model").into(),
            messages,
            themes,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub enum Status {
    Approval,
    Login,
    Quota,
    Running,
    Queued,
    Idle,
    #[default]
    Unknown,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Approval => "Approval",
            Self::Login => "Login needed",
            Self::Running => "Running",
            Self::Queued => "Queued",
            Self::Quota => "Usage limit",
            Self::Idle => "Idle",
            Self::Unknown => "Unobserved",
        }
    }
    pub fn inbox(self) -> bool {
        self < Self::Idle
    }
}

pub struct Entry {
    pub id: String,
    pub saved: Option<Arc<Snapshot>>,
    pub thread: Option<i64>,
    pub status: Status,
    pub queued: u64,
    pub modified: SystemTime,
}

impl Entry {
    pub fn title(&self) -> &str {
        self.saved
            .as_ref()
            .map_or("No saved transcript", |s| &s.title)
    }
}

#[derive(Default)]
pub struct Catalog {
    pub entries: Vec<Entry>,
    pub live_until: Option<SystemTime>,
    pub skipped: usize,
    pub warning: Option<&'static str>,
}

impl Catalog {
    pub fn expire_live(&mut self) -> bool {
        if self
            .live_until
            .is_some_and(|until| SystemTime::now() >= until)
        {
            self.live_until = None;
            for entry in &mut self.entries {
                entry.status = Status::Unknown;
                entry.queued = 0;
            }
            return true;
        }
        false
    }
}

// Snapshot identity includes the inode so atomic replacement invalidates the cache.
type Fingerprint = (u64, u64, u64, SystemTime);
#[derive(Default)]
pub struct Reader(HashMap<String, (Fingerprint, Option<Arc<Snapshot>>)>);
type Mappings = Vec<(i64, Option<String>)>;

fn mappings(dir: &Path) -> Result<Mappings> {
    private(dir, true)?;
    let path = dir.join("state.sqlite3");
    private(&path, false)?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(std::time::Duration::from_millis(250))?;
    let mut stmt = db.prepare("SELECT thread, session FROM sessions ORDER BY thread")?;
    Ok(stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

fn live(dir: &Path, root: &Path, now: SystemTime) -> Option<(Value, SystemTime)> {
    private(dir, true).ok()?;
    let (file, meta) = open_private(&dir.join("cockpit.json")).ok()?;
    let modified = meta.modified().ok()?;
    let until = modified.checked_add(std::time::Duration::from_secs(6))?;
    if now < modified || now >= until {
        return None;
    }
    let data = read_json(file, 1024 * 1024).ok()?;
    if data["version"] != 1
        || data["connected"] != true
        || !data["threads"].is_object()
        || Path::new(data["sessions"].as_str()?) != root.canonicalize().ok()?
    {
        return None;
    }
    Some((data, until))
}

fn state(data: Option<&Value>, thread: i64) -> (Status, u64) {
    let Some(row) = data.and_then(|d| d["threads"].get(thread.to_string())) else {
        return (Status::Unknown, 0);
    };
    let queued = row["queued"].as_u64().unwrap_or(0);
    let status = match row["state"].as_str() {
        Some("idle") if queued > 0 => Status::Queued,
        Some("idle") => Status::Idle,
        Some("awaiting approval") => Status::Approval,
        Some("Codex login unavailable") => Status::Login,
        Some("paused for Codex usage limit") => Status::Quota,
        Some(
            "waiting for checkout"
            | "waiting for checkout after Codex usage limit"
            | "reacquiring checkout after Codex usage limit",
        ) => Status::Queued,
        Some("running") => Status::Running,
        _ => Status::Unknown,
    };
    (status, queued)
}

impl Reader {
    pub fn read(&mut self, root: &Path, discord: Option<&Path>) -> Catalog {
        let mut out = Catalog::default();
        let mut snapshots = HashMap::new();
        let mut current = HashMap::new();
        match private(root, true).and_then(|()| Ok(fs::read_dir(root)?)) {
            Ok(files) => {
                for path in files.filter_map(|f| f.ok().map(|f| f.path())) {
                    let Some(id) = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .and_then(|s| s.strip_suffix(".json"))
                        .filter(|id| valid_id(id))
                    else {
                        continue;
                    };
                    let Ok((file, m)) = open_private(&path) else {
                        out.skipped += 1;
                        continue;
                    };
                    let modified = m.modified().unwrap_or(UNIX_EPOCH);
                    let key = (m.dev(), m.ino(), m.len(), modified);
                    let saved = match self.0.remove(id) {
                        Some((old, saved)) if old == key => saved,
                        _ => read_json(file, 64 * 1024 * 1024)
                            .and_then(Snapshot::parse)
                            .ok()
                            .map(Arc::new),
                    };
                    if let Some(saved) = &saved {
                        snapshots.insert(id.to_owned(), (Arc::clone(saved), modified));
                    } else {
                        out.skipped += 1;
                    }
                    current.insert(id.to_owned(), (key, saved));
                }
            }
            Err(_) if !matches!(fs::symlink_metadata(root), Err(e) if e.kind() == std::io::ErrorKind::NotFound) => {
                out.warning = Some("Session directory unreadable or not private")
            }
            Err(_) => {}
        }
        self.0 = current;
        if let Some(dir) = discord {
            if let Ok(rows) = mappings(dir) {
                let live = live(dir, root, SystemTime::now());
                out.live_until = live.as_ref().map(|(_, until)| *until);
                for (thread, id) in rows {
                    let (status, queued) = state(live.as_ref().map(|(data, _)| data), thread);
                    let (saved, modified) = id
                        .as_ref()
                        .and_then(|id| {
                            self.0
                                .get(id)
                                .and_then(|(key, saved)| Some((Arc::clone(saved.as_ref()?), key.3)))
                        })
                        .map_or((None, UNIX_EPOCH), |(s, m)| (Some(s), m));
                    if let Some(id) = &id {
                        snapshots.remove(id);
                    }
                    out.entries.push(Entry {
                        id: id.unwrap_or_else(|| format!("discord:{thread}")),
                        saved,
                        thread: Some(thread),
                        status,
                        queued,
                        modified,
                    });
                }
            } else if dir.exists() {
                out.warning = Some("Discord registry unreadable or not private");
            }
        }
        out.entries
            .extend(snapshots.into_iter().map(|(id, (saved, modified))| Entry {
                id,
                saved: Some(saved),
                thread: None,
                status: Status::Unknown,
                queued: 0,
                modified,
            }));
        out.entries
            .sort_unstable_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.id.cmp(&a.id)));
        out
    }
}

pub fn discord_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(".agent/discord"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
    use std::time::Duration;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "ag-cockpit-test-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn restrict(path: &Path) {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn save(path: &Path, data: Value) {
        fs::write(path, serde_json::to_vec(&data).unwrap()).unwrap();
        restrict(path);
    }

    fn message(role: &str, text: &str) -> Value {
        json!({"role":role, "content":[{"type":"text", "text":text}]})
    }

    #[test]
    fn merges_registry_with_private_snapshots_without_inventing_activity() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let db_path = root.join("state.sqlite3");
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions (thread INTEGER PRIMARY KEY, session TEXT);
                          INSERT INTO sessions VALUES (11, 'mapped'), (22, NULL);",
        )
        .unwrap();
        restrict(&db_path);
        let snapshot = json!({"version":1, "active":true, "workspace":"/work", "request":{"messages":[
            message("user", "[Compacted conversation: quota]"),
            message("user", "TUI approval workflow"),
            message("assistant", "Tests"),
            message("tool", "not visible")
        ]}});
        save(&root.join("mapped.json"), snapshot.clone());
        save(&root.join("retained.json"), snapshot.clone());
        save(&root.join("public.json"), snapshot);
        fs::set_permissions(root.join("public.json"), fs::Permissions::from_mode(0o644)).unwrap();
        symlink(root.join("mapped.json"), root.join("linked.json")).unwrap();
        let mut reader = Reader::default();
        let out = reader.read(root, Some(root));
        assert_eq!(out.entries.len(), 3);
        assert_eq!(out.skipped, 2);
        assert!(out.entries.iter().all(|e| e.status == Status::Unknown));
        let entry = out.entries.iter().find(|e| e.thread == Some(11)).unwrap();
        let saved = entry.saved.as_ref().unwrap();
        assert_eq!(saved.title, "TUI approval workflow");
        assert_eq!(saved.messages.len(), 3);
        assert_eq!(saved.themes[0], ["tui"]);
        assert_eq!(saved.themes[2], ["approval"]);
        assert!(saved.themes[3].is_empty());
        assert!(saved.themes[4].is_empty());
        assert!(
            out.entries
                .iter()
                .any(|e| e.thread.is_none() && e.id == "retained")
        );
        assert!(
            out.entries
                .iter()
                .any(|e| e.thread == Some(22) && e.saved.is_none())
        );
        assert!(reader.read(root, Some(root)).entries.iter().any(|e| {
            e.thread == Some(11) && e.saved.as_ref().is_some_and(|s| Arc::ptr_eq(s, saved))
        }));
    }

    #[test]
    fn heartbeat_requires_private_fresh_connected_matching_root() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let path = root.join("cockpit.json");
        let mut data = json!({"version":1, "connected":true, "sessions":root.canonicalize().unwrap(),
            "threads":{"11":{"state":"awaiting approval", "queued":2}}});
        save(&path, data.clone());
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let (heartbeat, expiry) = live(root, root, mtime + Duration::from_secs(5)).unwrap();
        assert_eq!(state(Some(&heartbeat), 11), (Status::Approval, 2));
        assert_eq!(state(Some(&heartbeat), 12), (Status::Unknown, 0));
        assert!(live(root, root, expiry).is_none());
        assert!(live(root, root, mtime - Duration::from_secs(1)).is_none());
        assert!(live(root, &root.join("wrong-root"), mtime).is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(live(root, root, mtime).is_none());
        data["connected"] = json!(false);
        save(&path, data);
        assert!(live(root, root, fs::metadata(&path).unwrap().modified().unwrap()).is_none());
    }
}
