// A release bumps package.json's version, not the crate's.
fn main() {
    println!("cargo::rerun-if-changed=package.json");
    let manifest = std::fs::read_to_string("package.json").expect("package.json is readable");
    let version = manifest
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("\"version\": \"")?
                .strip_suffix("\",")
        })
        .expect("package.json has a version");
    println!("cargo::rustc-env=MOQ_WASM_JS_VERSION={version}");
}
