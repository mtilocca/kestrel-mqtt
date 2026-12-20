fn main() {
    // esp-hal's linker script.
    println!("cargo:rustc-link-arg=-Tlinkall.x");
}
