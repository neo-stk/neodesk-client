use std::{fs, io, path::Path};

pub(super) fn has_server_process(proc_dir: &Path, executable: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(proc_dir)?.filter_map(Result::ok).any(|entry| {
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            return false;
        }
        let process = entry.path();
        if !fs::read_link(process.join("exe")).is_ok_and(|path| path == executable) {
            return false;
        }
        fs::read(process.join("cmdline")).is_ok_and(|args| {
            // argv[0] may be a symlink or a name chosen by the caller.
            args.split(|&byte| byte == 0).nth(1) == Some(b"--server".as_slice())
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::symlink, path::PathBuf, time::SystemTime};

    struct ProcFixture(PathBuf);

    impl Drop for ProcFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn recognises_the_server_when_the_executable_name_contains_spaces_and_metacharacters() {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let proc = ProcFixture(
            std::env::temp_dir().join(format!("neodesk-proc-{}-{stamp}", std::process::id())),
        );
        fs::create_dir(&proc.0).unwrap();
        let executable = Path::new("/opt/NeoDesk Desktop [test] & tools/neodesk; test");
        let add_process = |pid: &str, target: &Path, args: &[u8]| {
            let process = proc.0.join(pid);
            fs::create_dir(&process).unwrap();
            symlink(target, process.join("exe")).unwrap();
            let mut cmdline = executable.as_os_str().as_encoded_bytes().to_vec();
            cmdline.extend_from_slice(args);
            fs::write(process.join("cmdline"), cmdline).unwrap();
        };

        // This argv[0] can be copied by another executable.
        add_process("1", Path::new("/usr/bin/other"), b"\0--server\0");
        add_process("2", executable, b"\0--server-preview\0");
        add_process("3", executable, b"\0--config\0--server\0");
        assert!(!has_server_process(&proc.0, executable).unwrap());

        add_process("4", executable, b"\0--server\0");
        assert!(has_server_process(&proc.0, executable).unwrap());
    }
}
