fn main() {
    // Bake-at-release env vars (scout-architecture.md): re-evaluate the
    // option_env!s when these change so local incremental builds never cache
    // stale release metadata.
    println!("cargo:rerun-if-env-changed=SCOUT_TELEMETRY_ENDPOINT");
    println!("cargo:rerun-if-env-changed=SCOUT_FEEDBACK_ENDPOINT");
}
