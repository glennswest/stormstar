//! A small unsigned RPM, for the test container: `mkrpm NAME VERSION RELEASE ARCH OUT`.
//! It installs `/usr/share/<name>/version`, holding the version and architecture.

use anyhow::Context;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [name, version, release, arch, out] = args.as_slice() else {
        anyhow::bail!("usage: mkrpm NAME VERSION RELEASE ARCH OUT");
    };
    let content = std::env::temp_dir().join(format!("mkrpm-{}", std::process::id()));
    std::fs::write(&content, format!("{version} {arch}\n"))?;
    let built = rpm::PackageBuilder::new(name, version, "MIT", arch, "A StormStar test package")
        .release(release.as_str())
        .description("Installed by stormstar-test from a channel.")
        .compression(rpm::CompressionType::Gzip)
        .with_file(&content, rpm::FileOptions::new(format!("/usr/share/{name}/version")))
        .and_then(|b| b.build());
    std::fs::remove_file(&content)?;
    built?.write_file(out).with_context(|| out.clone())?;
    Ok(())
}
