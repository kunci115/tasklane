//! The installer for Claude Desktop (docs/design/15-mcp-for-developers.md): a Desktop Extension, a `.mcpb` file, which is
//! a zip with a manifest and a small program. It is made for one person at the moment their token is made, holds that
//! token and the address of the orchestrator, and is installed by opening the file. Claude Desktop starts the program
//! (`assets/mcp-bridge.js`, which needs only the Node that Claude Desktop brings) and the program speaks to the
//! orchestrator over HTTP, so a person who never uses a terminal can connect.
//!
//! The file holds a token, and the server keeps no token in the clear. So the file is made when the token is made, held
//! in memory for a quarter of an hour, and given to the person who made it at most three times (a download that failed
//! must be tried again); then it is gone. Nothing is written to disk.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// The program in the bundle.
const BRIDGE: &str = include_str!("../../assets/mcp-bridge.js");
/// How long a file is kept, and how many times it may be downloaded.
const HOLD_FOR: Duration = Duration::from_secs(15 * 60);
const DOWNLOADS: u8 = 3;
/// At most this many files are held at once; the oldest goes first.
const MAX_HELD: usize = 100;

/// CRC-32 of the zip format (the reflected polynomial 0xEDB88320). Cost: O(n).
pub(crate) fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 == 1 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    };
    let mut c = 0xFFFF_FFFFu32;
    for b in data {
        c = TABLE[((c ^ *b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

fn le16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn le32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

/// A zip archive with every file stored, not compressed: a few kilobytes of text gain nothing from it, and a writer that
/// only stores is short enough to be read and tested. The time of every file is 1 January 1980, so the same files make
/// the same archive. Names are plain ASCII.
/// Cost: O(total size of the files), one pass for the checksums and one for the copy.
pub(crate) fn zip_store(files: &[(&str, &[u8])]) -> Vec<u8> {
    const TIME: u16 = 0;
    const DATE: u16 = (1 << 5) | 1;
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let (n, len) = (name.as_bytes(), data.len() as u32);
        le32(&mut out, 0x0403_4b50);
        le16(&mut out, 20);
        le16(&mut out, 0x0800);
        le16(&mut out, 0);
        le16(&mut out, TIME);
        le16(&mut out, DATE);
        le32(&mut out, crc);
        le32(&mut out, len);
        le32(&mut out, len);
        le16(&mut out, n.len() as u16);
        le16(&mut out, 0);
        out.extend_from_slice(n);
        out.extend_from_slice(data);

        le32(&mut central, 0x0201_4b50);
        le16(&mut central, 0x0314);
        le16(&mut central, 20);
        le16(&mut central, 0x0800);
        le16(&mut central, 0);
        le16(&mut central, TIME);
        le16(&mut central, DATE);
        le32(&mut central, crc);
        le32(&mut central, len);
        le32(&mut central, len);
        le16(&mut central, n.len() as u16);
        le16(&mut central, 0);
        le16(&mut central, 0);
        le16(&mut central, 0);
        le16(&mut central, 0);
        le32(&mut central, 0o100_644 << 16);
        le32(&mut central, offset);
        central.extend_from_slice(n);
    }
    let start = out.len() as u32;
    out.extend_from_slice(&central);
    le32(&mut out, 0x0605_4b50);
    le16(&mut out, 0);
    le16(&mut out, 0);
    le16(&mut out, files.len() as u16);
    le16(&mut out, files.len() as u16);
    le32(&mut out, central.len() as u32);
    le32(&mut out, start);
    le16(&mut out, 0);
    out
}

/// The version of a bundle made at this moment: `1.<days>.<seconds of the day>` since 1970, so a newer file is a higher
/// version and installing it replaces the older one. Cost: O(1).
pub(crate) fn version(unix: u64) -> String {
    format!("1.{}.{}", unix / 86_400, unix % 86_400)
}

/// The manifest of the extension (the MCPB format, manifest version 0.3). It says who the token acts as, so the person
/// sees it when Claude Desktop asks to install, and passes the address and the token to the program as environment
/// variables. Cost: O(1).
pub(crate) fn manifest(url: &str, token: &str, who: &str, role: &str, version: &str) -> Value {
    json!({
        "manifest_version": "0.3",
        "name": "tasklane",
        "display_name": "tasklane",
        "version": version,
        "description": "Ask where work stands and hand work to tasklane, from Claude.",
        "long_description": format!(
            "Connects Claude to tasklane at {url}.\n\nThis file holds a personal token and acts as **{who}** ({role}): do not send it to anyone. Through it Claude can read the tickets, make tickets (the plan of each waits for a person to approve it) and answer the agent's questions. It cannot approve, merge or release anything. If this computer is lost, revoke the token in tasklane under My account."
        ),
        "author": {"name": "tasklane"},
        "server": {
            "type": "node",
            "entry_point": "server/index.js",
            "mcp_config": {
                "command": "node",
                "args": ["${__dirname}/server/index.js"],
                "env": {"MCP_URL": url, "MCP_AUTH": format!("Bearer {token}")}
            }
        },
        "tools_generated": true,
        "keywords": ["tasklane", "orchestrator", "tickets"],
        "compatibility": {"platforms": ["darwin", "win32", "linux"], "runtimes": {"node": ">=18.0.0"}}
    })
}

/// The `.mcpb` file for a person. `base` is the address of the console as the person reached it. Cost: O(size of the
/// program), a few kilobytes.
pub(crate) fn bundle(base: &str, token: &str, who: &str, role: &str, unix: u64) -> Vec<u8> {
    let manifest = manifest(&format!("{base}/mcp"), token, who, role, &version(unix));
    let text = serde_json::to_string_pretty(&manifest).unwrap_or_default();
    zip_store(&[
        ("manifest.json", text.as_bytes()),
        ("server/index.js", BRIDGE.as_bytes()),
    ])
}

struct Held {
    bytes: Arc<Vec<u8>>,
    principal: i64,
    made: Instant,
    left: u8,
}

/// The files that are held, by name.
#[derive(Default)]
struct Store(Mutex<HashMap<String, Held>>);

impl Store {
    /// Keep a file for the person it was made for, under a name nobody can guess; the name is returned. Files past their
    /// time go first, then, when there are too many, the oldest. Cost: O(H) for the H <= 100 files held.
    fn hold_at(&self, principal: i64, bytes: Vec<u8>, made: Instant) -> String {
        let mut buf = [0u8; 16];
        getrandom::fill(&mut buf).expect("operating system randomness");
        let id: String = buf.iter().map(|b| format!("{b:02x}")).collect();
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, h| h.made.elapsed() < HOLD_FOR);
        if m.len() >= MAX_HELD {
            if let Some(oldest) = m.iter().min_by_key(|(_, h)| h.made).map(|(k, _)| k.clone()) {
                m.remove(&oldest);
            }
        }
        m.insert(
            id.clone(),
            Held {
                bytes: Arc::new(bytes),
                principal,
                made,
                left: DOWNLOADS,
            },
        );
        id
    }

    /// The file, for the person it was made for and nobody else, while it is held. The third download, and any after the
    /// time is up, find nothing. Cost: O(H).
    fn take(&self, id: &str, principal: i64) -> Option<Arc<Vec<u8>>> {
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, h| h.made.elapsed() < HOLD_FOR);
        let h = m.get_mut(id)?;
        if h.principal != principal {
            return None;
        }
        let bytes = h.bytes.clone();
        h.left -= 1;
        if h.left == 0 {
            m.remove(id);
        }
        Some(bytes)
    }
}

fn store() -> &'static Store {
    static STORE: OnceLock<Store> = OnceLock::new();
    STORE.get_or_init(Store::default)
}

/// Hold a file for the person it was made for; the name to fetch it by. See `Store::hold_at`.
pub(crate) fn hold(principal: i64, bytes: Vec<u8>) -> String {
    store().hold_at(principal, bytes, Instant::now())
}

/// The file, if it is held for this person. See `Store::take`.
pub(crate) fn take(id: &str, principal: i64) -> Option<Arc<Vec<u8>>> {
    store().take(id, principal)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a zip reader does: the end record, the directory, then each file with its checksum.
    fn read_zip(z: &[u8]) -> Vec<(String, Vec<u8>)> {
        let u16_at = |i: usize| u16::from_le_bytes([z[i], z[i + 1]]) as usize;
        let u32_at = |i: usize| u32::from_le_bytes([z[i], z[i + 1], z[i + 2], z[i + 3]]);
        let end = z.len() - 22;
        assert_eq!(u32_at(end), 0x0605_4b50, "end of central directory");
        let (n, size, start) = (
            u16_at(end + 10),
            u32_at(end + 12) as usize,
            u32_at(end + 16) as usize,
        );
        assert_eq!(start + size, end);
        let mut at = start;
        let mut files = Vec::new();
        for _ in 0..n {
            assert_eq!(u32_at(at), 0x0201_4b50);
            let (crc, len, name_len) = (u32_at(at + 16), u32_at(at + 24) as usize, u16_at(at + 28));
            let offset = u32_at(at + 42) as usize;
            let name = String::from_utf8(z[at + 46..at + 46 + name_len].to_vec()).unwrap();
            assert_eq!(u32_at(offset), 0x0403_4b50);
            let local_name = u16_at(offset + 26);
            let data = z[offset + 30 + local_name..offset + 30 + local_name + len].to_vec();
            assert_eq!(crc32(&data), crc, "checksum of {name}");
            files.push((name, data));
            at += 46 + name_len;
        }
        files
    }

    #[test]
    fn the_checksum_is_the_one_zip_readers_expect() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn a_zip_of_stored_files_reads_back_the_same() {
        let z = zip_store(&[
            ("a.txt", b"hello"),
            ("dir/b.js", b"x".repeat(5000).as_slice()),
            ("empty", b""),
        ]);
        let files = read_zip(&z);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0], ("a.txt".to_string(), b"hello".to_vec()));
        assert_eq!(files[1].0, "dir/b.js");
        assert_eq!(files[1].1.len(), 5000);
        assert!(files[2].1.is_empty());
        assert_eq!(
            zip_store(&[("a.txt", b"hello")]),
            zip_store(&[("a.txt", b"hello")]),
            "the same files, the same archive"
        );
    }

    #[test]
    fn a_later_bundle_has_a_higher_version() {
        assert_eq!(version(0), "1.0.0");
        assert_eq!(version(86_400 + 5), "1.1.5");
        let a = version(1_800_000_000);
        let b = version(1_800_000_060);
        let part = |v: &str, i: usize| v.split('.').nth(i).unwrap().parse::<u64>().unwrap();
        assert!(part(&b, 2) > part(&a, 2) || part(&b, 1) > part(&a, 1));
    }

    #[test]
    fn the_bundle_has_a_manifest_that_names_the_person_and_the_program_that_speaks_to_the_orchestrator(
    ) {
        let token = format!("tlm_{}", "ab".repeat(32));
        let z = bundle(
            "http://192.0.2.17:8080",
            &token,
            "github:alice",
            "member",
            1_800_000_000,
        );
        let files = read_zip(&z);
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["manifest.json", "server/index.js"]);
        let m: Value = serde_json::from_slice(&files[0].1).unwrap();
        assert_eq!(m["manifest_version"], "0.3");
        assert_eq!(m["name"], "tasklane");
        assert_eq!(m["server"]["type"], "node");
        assert_eq!(m["server"]["entry_point"], "server/index.js");
        assert_eq!(m["server"]["mcp_config"]["command"], "node");
        assert_eq!(
            m["server"]["mcp_config"]["args"][0],
            "${__dirname}/server/index.js"
        );
        assert_eq!(
            m["server"]["mcp_config"]["env"]["MCP_URL"],
            "http://192.0.2.17:8080/mcp"
        );
        assert_eq!(
            m["server"]["mcp_config"]["env"]["MCP_AUTH"],
            format!("Bearer {token}")
        );
        assert!(m["long_description"]
            .as_str()
            .unwrap()
            .contains("github:alice"));
        assert_eq!(m["author"]["name"], "tasklane");
        assert_eq!(std::str::from_utf8(&files[1].1).unwrap(), BRIDGE);
        assert!(
            !BRIDGE.contains("tlm_") && !BRIDGE.contains("192.0.2"),
            "the program has no token and no address of its own: they come from the manifest"
        );
    }

    #[test]
    fn a_file_is_for_the_person_it_was_made_for_three_times() {
        let s = Store::default();
        let id = s.hold_at(7, b"file".to_vec(), Instant::now());
        assert_eq!(id.len(), 32);
        assert!(
            s.take(&id, 8).is_none(),
            "somebody else gets nothing, and it does not use a download up"
        );
        assert!(s.take("no-such-file", 7).is_none());
        for _ in 0..3 {
            assert_eq!(s.take(&id, 7).unwrap().as_slice(), b"file");
        }
        assert!(s.take(&id, 7).is_none(), "the fourth finds nothing");
        assert_ne!(
            s.hold_at(7, vec![], Instant::now()),
            s.hold_at(7, vec![], Instant::now()),
            "names are not repeated"
        );
    }

    #[test]
    fn a_file_past_its_time_is_gone_and_too_many_make_the_oldest_go() {
        let s = Store::default();
        if let Some(old) = Instant::now().checked_sub(HOLD_FOR + Duration::from_secs(5)) {
            let id = s.hold_at(9, b"old".to_vec(), old);
            assert!(s.take(&id, 9).is_none());
        }
        let first = s.hold_at(11, b"first".to_vec(), Instant::now());
        for _ in 0..MAX_HELD {
            s.hold_at(11, b"more".to_vec(), Instant::now());
        }
        assert!(s.take(&first, 11).is_none(), "the oldest was let go");
        assert_eq!(s.0.lock().unwrap().len(), MAX_HELD);
    }

    #[test]
    fn the_shared_store_hands_a_file_to_its_person() {
        let id = hold(31, b"shared".to_vec());
        assert!(take(&id, 32).is_none());
        assert_eq!(take(&id, 31).unwrap().as_slice(), b"shared");
    }
}
