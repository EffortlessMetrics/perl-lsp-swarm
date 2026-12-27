//! Throwaway probe, never merged. It always fails so that its report is printed.
#[test]
fn uri_probe_report() -> Result<(), Box<dyn std::error::Error>> {
    let out = std::process::Command::new("python")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/windows_probe.py"))
        .output()?;
    println!("{}", String::from_utf8_lossy(&out.stdout));
    println!("{}", String::from_utf8_lossy(&out.stderr));
    Err("report printed above".into())
}
