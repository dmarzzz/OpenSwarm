//! C11 `template-wait` phase, compiled through `#[path]` until `mod template_wait;` is wired
//! (`notes/c11-wiring.patch`). Portable: a scripted [`TemplateHost`]; a real restore is native
//! only.

#[path = "../src/template_wait.rs"]
mod template_wait;

/// Native: a restored clone dials 4003, reseeds on the VMGenID notification and binds.
#[test]
#[ignore = "NATIVE ONLY: needs a Firecracker 1.17 restore with VMGenID on the Linux x86-64 worker"]
fn native_restored_guest_binds() {
    panic!("runs only inside a restored guest on the dedicated worker");
}
