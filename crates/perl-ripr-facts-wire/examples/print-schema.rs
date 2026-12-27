// The example's sole purpose is artifact publication: generated schema bytes
// belong on stdout so callers can redirect them without a filesystem API.
#![expect(clippy::print_stdout, reason = "schema printer emits artifact bytes to stdout")]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    print!("{}", perl_ripr_facts_wire::try_generated_schema_json_pretty()?);
    Ok(())
}
