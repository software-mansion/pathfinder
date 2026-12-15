/// DUMMY, for testing the benchmarks only: an extra index that `table-sizes`
/// and `table-growth` should show.
pub(crate) fn migrate(tx: &rusqlite::Transaction<'_>) -> anyhow::Result<()> {
    tx.execute_batch(
        "CREATE INDEX block_headers_state_commitment ON block_headers(state_commitment);",
    )?;
    Ok(())
}
