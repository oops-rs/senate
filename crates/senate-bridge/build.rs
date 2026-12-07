fn main() {
    // A Windows main thread gets 1 MiB of stack, Unix 8 MiB; the CLI's
    // futures are sized for the latter.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
        println!("cargo:rustc-link-arg-tests=/STACK:8388608");
    }
}
