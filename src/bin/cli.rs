fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(nvidia_fix::cli::run_cli(&args));
}
