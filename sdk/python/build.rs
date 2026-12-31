fn main() {
    // macOS leaves the Python symbols of an extension module for the interpreter to resolve at load time.
    pyo3_build_config::add_extension_module_link_args();

    // A release bumps pyproject.toml's version, not the crate's.
    println!("cargo::rerun-if-changed=pyproject.toml");
    let manifest = std::fs::read_to_string("pyproject.toml").expect("pyproject.toml is readable");
    let version = manifest
        .lines()
        .find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"'))
        .expect("pyproject.toml has a version");
    println!("cargo::rustc-env=MOQ_WASM_PYTHON_VERSION={version}");
}
