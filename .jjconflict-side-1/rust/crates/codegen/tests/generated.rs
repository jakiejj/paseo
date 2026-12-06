//! The checked-in TypeScript in `rust/client-ts/src/generated` matches the
//! registry. Fails when a method or topic changed without regenerating:
//! run `cargo run -p paseo-codegen -- ts` in rust/.

#[tokio::test]
async fn checked_in_typescript_is_current() -> anyhow::Result<()> {
    let reg = paseo_codegen::load_registry().await?;
    let (files, _) = paseo_codegen::generate(&reg);
    let diffs = paseo_codegen::diff(&paseo_codegen::default_out_dir(), &files)?;
    assert!(
        diffs.is_empty(),
        "generated TypeScript is stale ({}); run `cargo run -p paseo-codegen -- ts` in rust/",
        diffs.join(", ")
    );
    Ok(())
}

#[tokio::test]
async fn every_client_method_is_in_the_map() -> anyhow::Result<()> {
    let reg = paseo_codegen::load_registry().await?;
    let (files, _) = paseo_codegen::generate(&reg);
    let api = &files
        .iter()
        .find(|f| f.name == "api.ts")
        .ok_or_else(|| anyhow::anyhow!("no api.ts"))?
        .contents;
    for m in reg.methods.values() {
        let listed = api.contains(&format!("  \"{}\": {{\n", m.name));
        let internal = m.opts.perm == paseo_core::registry::Perm::Internal;
        assert_eq!(listed, !internal, "{}", m.name);
    }
    Ok(())
}
