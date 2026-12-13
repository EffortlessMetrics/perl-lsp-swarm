// The example's sole purpose is fixture publication: canonical typed-example
// bytes belong on stdout so callers can redirect them without a filesystem API.
#![expect(clippy::print_stdout, reason = "fixture printer emits artifact bytes to stdout")]

#[path = "../tests/support/fixture_support.rs"]
mod fixture_support;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut out = serde_json::to_string_pretty(&fixture_support::fixture_packet())?;
    out.push('\n');
    print!("{out}");
    Ok(())
}
