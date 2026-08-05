use std::process::Command;

fn run_with_target(target: &str) -> std::io::Result<std::process::Output> {
    Command::new(env!("CARGO_BIN_EXE_pdf-translate"))
        .args([
            "this-input-must-not-exist.pdf",
            "--target",
            target,
            "--no-cache",
        ])
        .output()
}

#[test]
fn unsupported_target_fails_before_input_pdf_is_touched() -> std::io::Result<()> {
    let output = run_with_target("zh-CN")?;
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success());
    assert!(
        stderr.contains("unsupported target language for PDF rendering: zh-CN"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        !stderr.contains("Failed to resolve input path"),
        "input PDF was touched before target validation: {stderr}"
    );
    Ok(())
}

#[test]
fn arabic_target_passes_validation() -> std::io::Result<()> {
    let output = run_with_target("ar")?;
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success());
    assert!(
        stderr.contains("Failed to resolve input path"),
        "supported Arabic target did not reach input handling: {stderr}"
    );
    assert!(
        !stderr.contains("unsupported target language for PDF rendering"),
        "supported Arabic target was rejected: {stderr}"
    );
    Ok(())
}
