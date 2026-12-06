fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(vigil::cli::main(args));
}
