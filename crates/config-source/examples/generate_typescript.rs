#[path = "support/typescript.rs"]
mod typescript;

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn run() -> typescript::Result<()> {
    let check = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [arg] if arg == "--check" => true,
        [arg] if arg == "--help" || arg == "-h" => {
            println!(
                "Generate config-source TypeScript (requires Deno).\nUsage: cargo run -p config-source --example generate_typescript -- [--check]"
            );
            return Ok(());
        }
        args => return Err(format!("unexpected arguments: {args:?}").into()),
    };
    let generated = typescript::generated()?;
    let destination = typescript::destination();
    if check {
        typescript::check(&generated, &destination)?;
        println!("{} is current", destination.display());
    } else {
        typescript::write(&generated, &destination)?;
        println!("generated {}", destination.display());
    }
    Ok(())
}
