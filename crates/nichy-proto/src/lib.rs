//! JSON-lines wire protocol between the cachy-nichy TUI and its root helper.

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const PROTO_VERSION: u32 = 1;

/// The helper's Warning log line when it refuses a Cancel because packages are being
/// installed. The TUI recognises it and shows its Can't stop popup.
pub const CANT_STOP: &str =
    "Can't stop now: packages are being installed. Stopping here could leave the system broken.";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    SysUpgrade { ignore: Vec<String> },
    Proceed,
    Abort,
    Answer { id: u64, answer: Answer },
    Cancel,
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
    fn stages_are_ordered() {
        assert!(Stage::Sync < Stage::Download && Stage::Install < Stage::Hooks);
    }
}
