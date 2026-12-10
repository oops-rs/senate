fn main() {
    // A Windows main thread gets 1 MiB of stack, Unix 8 MiB; the library's
    // futures are sized for the latter, and its tests run them on the main
    // thread. The `senate` binary sets the same in crates/senate/build.rs.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg-tests=/STACK:8388608");
    }
}
