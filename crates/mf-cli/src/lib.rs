//! Library entry point exposing the CLI server for integration testing and local hosting.

#[cfg(unix)]
pub mod server;

/// Support package resolution strategy matching the CLI build configuration.
pub fn support_packages() -> mf_compiler::SupportPackages {
    #[cfg(feature = "development-support")]
    {
        let crates_dir = std::env::var_os("MF_DEV_SUPPORT_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".."));
        mf_compiler::SupportPackages::Local { crates_dir }
    }
    #[cfg(not(feature = "development-support"))]
    mf_compiler::SupportPackages::Registry
}
