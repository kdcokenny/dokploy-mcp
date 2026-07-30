use std::fs;

fn main() {
    println!("cargo:rerun-if-changed=../package.json");
    let package_json =
        fs::read_to_string("../package.json").expect("could not read the root package.json");
    let version = package_json
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("\"version\": \"")
                .and_then(|value| value.strip_suffix("\","))
        })
        .expect("could not find a JSON version field in the root package.json");
    println!("cargo:rustc-env=DOKPLOY_PACKAGE_VERSION={version}");
}
