//! Native kernel peer-credential tests; explicitly restricted to the dedicated root fixture root.
use super::*;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}
fn fixture() -> Fixture {
    assert_eq!(sys::euid(), 0);
    let base = PathBuf::from(
        std::env::var_os("OPENSWARM_NATIVE_TEST_ROOT").expect("dedicated fixture root"),
    );
    assert_eq!(base, Path::new("/opt/openswarm-rust/lifecycle-fixtures"));
    let metadata = std::fs::symlink_metadata(&base).unwrap();
    assert!(metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0);
    let path = base.join(format!("relay-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o755).create(&path).unwrap();
    Fixture(path)
}
async fn caller(path: &Path, uid: u32) -> Vec<u8> {
    let script = "import socket,sys\ns=socket.socket(socket.AF_UNIX); s.settimeout(2); s.connect(sys.argv[1])\ntry:\n s.sendall(b'fixture'); data=s.recv(32)\nexcept (ConnectionResetError,BrokenPipeError): data=b''\nsys.stdout.buffer.write(data)\n";
    let out = tokio::process::Command::new("/usr/bin/setpriv")
        .args([
            "--reuid",
            &uid.to_string(),
            "--regid",
            &uid.to_string(),
            "--clear-groups",
            "/usr/bin/python3",
            "-I",
            "-c",
            script,
        ])
        .arg(path)
        .env_clear()
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "fixture peer process failed");
    out.stdout
}

#[tokio::test]
#[ignore = "Linux root only; dedicated isolated worker fixture namespace"]
async fn native_relay_b_cannot_bridge_a_and_wrong_upstream_is_refused() {
    let fixture = fixture();
    let upstream_path = fixture.0.join("upstream.sock");
    let upstream = UnixListener::bind(&upstream_path).unwrap();
    let ingress = fixture.0.join("ingress.sock");
    let listener = UnixListener::bind(&ingress).unwrap();
    // Deliberately world-writable fixture socket: the actual denial must be SO_PEERCRED.
    std::fs::set_permissions(&ingress, std::fs::Permissions::from_mode(0o666)).unwrap();
    let (stop, receiver) = watch::channel(false);
    let relay_task = relay(listener, upstream_path.clone(), 2_000_101, Some(0), receiver, None);
    let response = tokio::spawn(async move {
        let (mut stream, _) = upstream.accept().await.unwrap();
        let mut bytes = [0; 7];
        stream.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"fixture");
        stream.write_all(b"accepted-A").await.unwrap();
        // A distinct VMM UID cannot cause a second upstream connect.
        assert!(tokio::time::timeout(Duration::from_millis(500), upstream.accept()).await.is_err());
    });
    assert_eq!(caller(&ingress, 2_000_101).await, b"accepted-A");
    assert!(caller(&ingress, 2_000_102).await.is_empty());
    response.await.unwrap();
    stop.send(true).unwrap();
    relay_task.await.unwrap().unwrap();

    let other = fixture.0.join("wrong.sock");
    let listener = UnixListener::bind(&other).unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o666)).unwrap();
    let upstream = UnixListener::bind(upstream_path.with_extension("wrong")).unwrap();
    let (stop, receiver) = watch::channel(false);
    let relay_task = relay(
        listener,
        upstream_path.with_extension("wrong"),
        2_000_101,
        Some(31_001),
        receiver,
        None,
    );
    let reader = tokio::spawn(async move {
        let (mut stream, _) = upstream.accept().await.unwrap();
        let mut bytes = [0; 8];
        assert_eq!(
            stream.read(&mut bytes).await.unwrap(),
            0,
            "bytes reached an unregistered service UID"
        );
    });
    assert!(caller(&other, 2_000_101).await.is_empty());
    reader.await.unwrap();
    stop.send(true).unwrap();
    relay_task.await.unwrap().unwrap();
    let owned = fixture.0.clone();
    drop(fixture);
    assert!(!owned.exists());
}

#[test]
#[ignore = "Linux root only; dedicated isolated worker fixture namespace"]
fn native_artifacts_are_bind_mounted_read_only_and_detached_before_removal() {
    let fixture = fixture();
    let source = fixture.0.join("sealed.ext4");
    std::fs::write(&source, b"sealed image bytes").unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o400)).unwrap();
    let root = fixture.0.join("jail").join("root");
    std::fs::DirBuilder::new().recursive(true).mode(0o755).create(&root).unwrap();
    let sealed = stage::Sealed::default();
    let verified = sealed.verify(&source, None).unwrap();
    assert!(verified.hashed);
    let target = root.join("rootfs.ext4");
    stage::bind(&verified, &target).unwrap();
    // the jail path is the sealed inode, read-only even for root, and readable by a jail uid
    let (s, t) = (std::fs::metadata(&source).unwrap(), std::fs::metadata(&target).unwrap());
    assert_eq!((s.dev(), s.ino()), (t.dev(), t.ino()));
    let write = std::fs::OpenOptions::new().write(true).open(&target).unwrap_err();
    assert_eq!(write.raw_os_error(), Some(libc::EROFS));
    let read = std::process::Command::new("/usr/bin/setpriv")
        .args(["--reuid", "2000101", "--regid", "2000101", "--clear-groups", "/usr/bin/cat"])
        .arg(&target)
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(read.stdout, b"sealed image bytes");
    // a second start of the same source mounts without reading it again
    let again = sealed.verify(&source, None).unwrap();
    assert!(!again.hashed);
    stage::bind(&again, &root.join("vmlinux")).unwrap();
    // a mounted jail cannot be removed; once detached it can, and the source is untouched
    assert!(std::fs::remove_dir_all(fixture.0.join("jail")).is_err());
    stage::unbind(&root).unwrap();
    std::fs::remove_dir_all(fixture.0.join("jail")).unwrap();
    assert_eq!(std::fs::read(&source).unwrap(), b"sealed image bytes");
    stage::unbind(&root).unwrap();
}
