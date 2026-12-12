fn main() {
    cc::Build::new()
        .cpp(true)
        .file("native.cpp")
        .compile("native");
}
