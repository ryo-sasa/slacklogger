// `sqlx::migrate!` embeds the migrations at compile time, but Cargo does not
// notice a new file in that directory. Rebuild when it changes, so a reused
// build cache cannot keep an old migration list.
fn main() {
    println!("cargo:rerun-if-changed=../../migrations");
}
