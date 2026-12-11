use std::env;
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = fastc_wrapper::run_wrapper(&args);
    process::exit(code);
}
