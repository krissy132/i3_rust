//! Temporary probe: which CARGO_BIN_EXE_* variables does cargo set?
#[test]
fn probe() {
    for (key, value) in std::env::vars() {
        if key.contains("CARGO_BIN_EXE") {
            println!("{key} = {value}");
        }
    }
}
