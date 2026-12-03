//! C11 template/restore mechanism. Portable tests live in the module (a fake API socket, an
//! unprivileged store). Anything needing KVM/Firecracker is `#[ignore]`d for the Linux worker.

/// Native: build one template from a real boot (pause, `/snapshot/create`, STOP, publish), then two
/// concurrent clones (RUST_SNAPSHOTS.md §5). Needs root, KVM and the pinned Firecracker 1.17.
#[test]
#[ignore = "NATIVE ONLY: needs root + /dev/kvm + pinned Firecracker 1.17 jailer; run on the Linux x86-64 worker"]
fn native_template_build_and_two_clones() {
    panic!("native acceptance runs on the dedicated worker, never as a portable pass");
}
