//! Fixed-path, bounded export for the Docker provider before it removes a stopped episode cohort.
//! This trusted root helper never accepts a path from the caller or follows a directory/file link.

use crate::settings::{Settings, EPISODES_DIR};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const CHUNK_BYTES: usize = 8192;
/// Shared with the host collector. Exceeding this fails collection; it never drops log bytes.
const MAX_WIRE_BYTES: usize = 128 * 1024 * 1024;

pub fn run() -> Result<(), String> {
    if crate::sys::uid() != 0 {
        return Err("requires root".into());
    }
    let s = Settings::resolve(Default::default(), crate::settings::from_env(std::env::vars())?)?;
    if !s.docker_prototype {
        return Err("requires the Docker prototype profile".into());
    }
    let cap = s.output_cap_kib * 1024;
    let stored_cap = cap + crate::episode::truncation_marker(cap).len() as u64;
    export_from(
        Path::new(EPISODES_DIR),
        s.episodes,
        stored_cap,
        &mut std::io::stdout().lock(),
        MAX_WIRE_BYTES,
    )
}

fn child(dir: &File, name: &str, directory: bool) -> Result<File, String> {
    crate::sys::open_child_nofollow(dir, name, directory)
        .map_err(|e| format!("open log entry: {e}"))
}

fn export_from(
    root: &Path,
    episodes: u32,
    cap: u64,
    out: &mut impl Write,
    wire_limit: usize,
) -> Result<(), String> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)
        .map_err(|e| format!("open episode directory: {e}"))?;
    // The root directory is root-owned 0700. After terminal facts, init stays alive for this
    // export until provider teardown. Enumeration supplies only integers; all subsequent opens
    // use held descriptors. The host checks coverage and byte counts against completion facts.
    let mut numbers = Vec::new();
    for entry in std::fs::read_dir(root).map_err(|e| format!("list episodes: {e}"))? {
        let entry = entry.map_err(|e| format!("list episode: {e}"))?;
        let name = entry.file_name().into_string().map_err(|_| "non-UTF8 episode name")?;
        let n = name
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0 && *n <= episodes && n.to_string() == name)
            .ok_or("invalid episode directory name")?;
        numbers.push(n);
        if numbers.len() > episodes as usize {
            return Err("too many episode directories".into());
        }
    }
    numbers.sort_unstable();
    let mut written = 0usize;
    for (index, n) in numbers.into_iter().enumerate() {
        if n != index as u32 + 1 {
            return Err("missing episode directory".into());
        }
        let episode = child(&dir, &n.to_string(), true)?;
        for stream in ["stdout", "stderr"] {
            let mut file = child(&episode, stream, false)?;
            let metadata = file.metadata().map_err(|e| format!("log metadata: {e}"))?;
            if !metadata.is_file() || metadata.len() > cap {
                return Err("log is not a regular bounded file".into());
            }
            let mut offset = 0u64;
            loop {
                let mut data = vec![0u8; CHUNK_BYTES];
                let read = file.read(&mut data).map_err(|e| format!("read log: {e}"))?;
                if read == 0 && offset != 0 {
                    break;
                }
                data.truncate(read);
                if offset + read as u64 > cap {
                    return Err("log exceeded its stream cap".into());
                }
                let mut line = serde_json::to_vec(&serde_json::json!({
                    "episode": n, "stream": stream, "offset": offset, "data": data,
                }))
                .map_err(|e| format!("encode log: {e}"))?;
                line.push(b'\n');
                written = written
                    .checked_add(line.len())
                    .filter(|n| *n <= wire_limit)
                    .ok_or("log export exceeds the total response cap")?;
                out.write_all(&line).map_err(|e| format!("write log: {e}"))?;
                offset += read as u64;
                if read == 0 {
                    break;
                }
            }
        }
    }
    out.flush().map_err(|e| format!("flush logs: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "swarm-export-{}-{}",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
            ));
            std::fs::create_dir(&p).unwrap();
            Self(p)
        }
        fn episode(&self, n: u32, stdout: &[u8], stderr: &[u8]) {
            let p = self.0.join(n.to_string());
            std::fs::create_dir(&p).unwrap();
            std::fs::write(p.join("stdout"), stdout).unwrap();
            std::fs::write(p.join("stderr"), stderr).unwrap();
        }
        fn export(&self, cap: u64, wire: usize) -> Result<Vec<u8>, String> {
            let mut out = Vec::new();
            export_from(&self.0, 3, cap, &mut out, wire)?;
            Ok(out)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn exact_binary_chunks_empty_streams_and_episode_order() {
        let t = Temp::new();
        let data: Vec<_> = (0..20_000).map(|n| (n % 256) as u8).collect();
        t.episode(2, b"later", b"error\0\xff");
        t.episode(1, &data, b"");
        let bytes = t.export(20_000, MAX_WIRE_BYTES).unwrap();
        let rows: Vec<serde_json::Value> = bytes
            .split(|b| *b == b'\n')
            .filter(|b| !b.is_empty())
            .map(|b| serde_json::from_slice(b).unwrap())
            .collect();
        assert_eq!(rows.len(), 6);
        let mut restored = Vec::new();
        for row in &rows[..3] {
            assert_eq!(row["episode"], 1);
            assert_eq!(row["stream"], "stdout");
            assert_eq!(row["offset"].as_u64().unwrap(), restored.len() as u64);
            let chunk: Vec<u8> = serde_json::from_value(row["data"].clone()).unwrap();
            assert!(chunk.len() <= CHUNK_BYTES);
            restored.extend(chunk);
        }
        assert_eq!(restored, data);
        assert_eq!(rows[3]["data"], serde_json::json!([]));
        assert_eq!(rows[4]["episode"], 2);
        assert_eq!(rows[5]["data"], serde_json::json!([101, 114, 114, 111, 114, 0, 255]));
    }

    #[test]
    fn missing_files_gaps_links_and_bounds_fail() {
        let t = Temp::new();
        t.episode(1, b"1234", b"");
        assert_eq!(t.export(3, MAX_WIRE_BYTES).unwrap_err(), "log is not a regular bounded file");
        assert_eq!(t.export(4, 1).unwrap_err(), "log export exceeds the total response cap");
        std::fs::remove_file(t.0.join("1/stderr")).unwrap();
        assert!(t.export(4, MAX_WIRE_BYTES).unwrap_err().starts_with("open log entry:"));
        symlink("stdout", t.0.join("1/stderr")).unwrap();
        assert!(t.export(4, MAX_WIRE_BYTES).unwrap_err().starts_with("open log entry:"));
        std::fs::remove_file(t.0.join("1/stderr")).unwrap();
        std::fs::write(t.0.join("1/stderr"), b"").unwrap();
        t.episode(3, b"", b"");
        assert_eq!(t.export(4, MAX_WIRE_BYTES).unwrap_err(), "missing episode directory");
        std::fs::remove_dir_all(t.0.join("3")).unwrap();
        symlink("1", t.0.join("2")).unwrap();
        assert!(t.export(4, MAX_WIRE_BYTES).unwrap_err().starts_with("open log entry:"));
    }
}
