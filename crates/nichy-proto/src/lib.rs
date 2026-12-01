//! JSON-lines wire protocol between the cachy-nichy TUI and its root helper.

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const PROTO_VERSION: u32 = 4;

/// The helper's Warning log line when it refuses a Cancel because packages are being
/// installed. The TUI recognises it and shows its Can't stop popup.
pub const CANT_STOP: &str =
    "Can't stop now: packages are being installed. Stopping here could leave the system broken.";

/// As [`CANT_STOP`], while packages are being removed.
pub const CANT_STOP_REMOVE: &str =
    "Can't stop now: packages are being removed. Stopping here could leave the system broken.";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    SysUpgrade {
        ignore: Vec<String>,
    },
    Proceed,
    Abort,
    Answer {
        id: u64,
        answer: Answer,
    },
    Cancel,
    ScanServices,
    RestartServices {
        units: Vec<String>,
    },
    CleanCache {
        keep_old: u32,
        keep_uninstalled: u32,
    },
    InstallPackages {
        names: Vec<String>,
    },
    Pacnew {
        path: String,
        action: PacnewAction,
    },
    /// Copies the newest backup of `original` (an `/etc/` path) back into place.
    RestoreConfig {
        original: String,
    },
    /// Removes `names` with `pacman -Rns` semantics, after a Plan and Proceed. Refused if
    /// the plan contains a protected package.
    RemovePackages {
        names: Vec<String>,
    },
    /// Marks `names` as explicitly installed (`explicit`) or as dependencies
    /// (`pacman -D --asexplicit/--asdeps`).
    SetReason {
        names: Vec<String>,
        explicit: bool,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PacnewAction {
    /// Back up the original, then move the `.pacnew` over it.
    Replace,
    /// Delete the `.pacnew` and keep the original.
    Remove,
    /// Back up the original only (before a merge); nothing else changes.
    Backup,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Yes,
    No,
    Choice(usize),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Hello {
        proto: u32,
        helper_version: String,
        libalpm: String,
    },
    Log {
        level: LogLevel,
        line: String,
    },
    Stage {
        stage: Stage,
    },
    DbSync {
        repo: String,
        done: u64,
        total: u64,
    },
    Plan {
        install: Vec<Planned>,
        remove: Vec<String>,
        download_total: u64,
    },
    Download {
        file: String,
        done: u64,
        total: u64,
    },
    DownloadDone {
        file: String,
        ok: bool,
    },
    Progress {
        op: Op,
        pkg: String,
        percent: u8,
        current: usize,
        howmany: usize,
    },
    Hook {
        name: String,
        desc: Option<String>,
        pos: usize,
        total: usize,
    },
    Question {
        id: u64,
        q: Question,
    },
    Services {
        units: Vec<String>,
    },
    ServiceResult {
        unit: String,
        active: bool,
        state: String,
    },
    Finished {
        ok: bool,
        error: Option<String>,
        upgraded: Vec<Planned>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Planned {
    pub name: String,
    pub old: Option<String>,
    pub new: String,
    pub download_size: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Sync,
    Prepare,
    Download,
    Install,
    Hooks,
    Done,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Install,
    Upgrade,
    Downgrade,
    Reinstall,
    Remove,
    Conflicts,
    Integrity,
    Keyring,
    Load,
    DiskSpace,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Error,
    Warning,
    Info,
    Debug,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Question {
    InstallIgnorepkg {
        pkg: String,
    },
    Replace {
        old: String,
        new: String,
        repo: String,
    },
    Conflict {
        pkg1: String,
        pkg2: String,
        reason: String,
    },
    Corrupted {
        file: String,
        reason: String,
    },
    ImportKey {
        fingerprint: String,
        uid: String,
    },
    SelectProvider {
        dep: String,
        providers: Vec<String>,
    },
    RemovePkgs {
        pkgs: Vec<String>,
    },
}

/// Writes one JSON object followed by `\n`, then flushes.
pub fn write_line<W: std::io::Write, T: Serialize>(w: &mut W, msg: &T) -> std::io::Result<()> {
    serde_json::to_writer(&mut *w, msg).map_err(std::io::Error::from)?;
    w.write_all(b"\n")?;
    w.flush()
}

pub fn read_line<T: DeserializeOwned>(line: &str) -> Result<T, serde_json::Error> {
    serde_json::from_str(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_event_round_trips() {
        let evs = vec![
            Event::Hello {
                proto: PROTO_VERSION,
                helper_version: "0.1.0".into(),
                libalpm: "16.0.1".into(),
            },
            Event::Question {
                id: 7,
                q: Question::SelectProvider {
                    dep: "java-runtime".into(),
                    providers: vec!["jre-openjdk".into(), "jre21-openjdk".into()],
                },
            },
            Event::Finished {
                ok: false,
                error: Some("boom".into()),
                upgraded: vec![],
            },
            Event::Services {
                units: vec!["sshd.service".into()],
            },
            Event::ServiceResult {
                unit: "sshd.service".into(),
                active: true,
                state: "active".into(),
            },
        ];
        for e in evs {
            let mut buf = Vec::new();
            write_line(&mut buf, &e).unwrap();
            assert!(buf.ends_with(b"\n"));
            assert_eq!(buf.iter().filter(|b| **b == b'\n').count(), 1);
            assert_eq!(
                read_line::<Event>(std::str::from_utf8(&buf).unwrap().trim_end()).unwrap(),
                e
            );
        }
    }
    #[test]
    fn request_wire_format_is_stable() {
        let mut buf = Vec::new();
        write_line(
            &mut buf,
            &Request::Answer {
                id: 3,
                answer: Answer::Choice(1),
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "{\"type\":\"answer\",\"id\":3,\"answer\":{\"choice\":1}}\n"
        );
    }
    #[test]
    fn request_v2_wire_format() {
        assert_eq!(PROTO_VERSION, 4);
        let mut buf = Vec::new();
        write_line(
            &mut buf,
            &Request::Pacnew {
                path: "/etc/x.pacnew".into(),
                action: PacnewAction::Replace,
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "{\"type\":\"pacnew\",\"path\":\"/etc/x.pacnew\",\"action\":\"replace\"}\n"
        );
        for r in [
            Request::ScanServices,
            Request::RestartServices {
                units: vec!["a.service".into()],
            },
            Request::CleanCache {
                keep_old: 3,
                keep_uninstalled: 0,
            },
            Request::InstallPackages {
                names: vec!["kernel-modules-hook".into()],
            },
        ] {
            let mut b = Vec::new();
            write_line(&mut b, &r).unwrap();
            assert_eq!(
                read_line::<Request>(std::str::from_utf8(&b).unwrap().trim_end()).unwrap(),
                r
            );
        }
    }
    #[test]
    fn proto_v3_round_trip() {
        assert_eq!(PROTO_VERSION, 4);
        let mut buf = Vec::new();
        write_line(
            &mut buf,
            &Request::Pacnew {
                path: "/etc/x.pacnew".into(),
                action: PacnewAction::Backup,
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "{\"type\":\"pacnew\",\"path\":\"/etc/x.pacnew\",\"action\":\"backup\"}\n"
        );
        let mut buf = Vec::new();
        write_line(
            &mut buf,
            &Request::RestoreConfig {
                original: "/etc/x".into(),
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "{\"type\":\"restore_config\",\"original\":\"/etc/x\"}\n"
        );
        for r in [
            Request::Pacnew {
                path: "/etc/x.pacnew".into(),
                action: PacnewAction::Backup,
            },
            Request::RestoreConfig {
                original: "/etc/x".into(),
            },
        ] {
            let mut b = Vec::new();
            write_line(&mut b, &r).unwrap();
            assert_eq!(
                read_line::<Request>(std::str::from_utf8(&b).unwrap().trim_end()).unwrap(),
                r
            );
        }
    }
    #[test]
    fn proto_v4_cleanup_requests() {
        assert_eq!(PROTO_VERSION, 4);
        let cases = [
            (
                Request::RemovePackages {
                    names: vec!["a".into(), "b".into()],
                },
                "{\"type\":\"remove_packages\",\"names\":[\"a\",\"b\"]}\n",
            ),
            (
                Request::SetReason {
                    names: vec!["a".into()],
                    explicit: true,
                },
                "{\"type\":\"set_reason\",\"names\":[\"a\"],\"explicit\":true}\n",
            ),
        ];
        for (r, wire) in cases {
            let mut b = Vec::new();
            write_line(&mut b, &r).unwrap();
            assert_eq!(String::from_utf8(b).unwrap(), wire);
            assert_eq!(read_line::<Request>(wire.trim_end()).unwrap(), r);
        }
    }
    #[test]
    fn stages_are_ordered() {
        assert!(Stage::Sync < Stage::Download && Stage::Install < Stage::Hooks);
    }
}
