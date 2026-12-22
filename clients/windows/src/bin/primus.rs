//! Primus's initial native Windows application shell.

#[cfg(windows)]
fn main() {
    if let Err(error) = freefall_windows::shell::run() {
        eprintln!("Primus: {error}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("primus-windows is a native Windows application");
    std::process::exit(2);
}
