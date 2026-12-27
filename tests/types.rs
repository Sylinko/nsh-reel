use std::process::Command;

#[test]
fn types_installs_the_checked_declaration_without_overwriting_user_files() {
    let app = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nsh-reel"));
    cmd.current_dir(app.path()).arg("types");
    assert!(cmd.output().unwrap().status.success());
    let path = app.path().join("nsh-reel.d.ts");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        include_bytes!("../ts/global.d.ts")
    );

    std::fs::write(&path, "// local declarations").unwrap();
    let output = cmd.output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("output_exists"));
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "// local declarations"
    );
}
