fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::process::exit(targone::cli::run_cli(args));
}
