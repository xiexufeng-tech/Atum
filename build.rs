// Modified for the Atum build.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=ATUM_BUILD_CHANNEL");
    println!("cargo:rerun-if-env-changed=ATUM_BUILD_ID");
    println!("cargo:rerun-if-env-changed=ATUM_BUILD_COMMIT");
}
