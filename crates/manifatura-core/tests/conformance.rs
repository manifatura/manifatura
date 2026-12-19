//! `MemoryStore` against the `Store` contract.

use std::sync::Arc;

use manifatura_core::{MemoryStore, Store};
use manifatura_testing::StoreChecks;

#[tokio::test]
async fn memory_store_keeps_the_store_contract() {
    let report = StoreChecks::new(|| {
        // One store for the check: "opening it again" is another handle on the same memory.
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        move || store.clone()
    })
    .deletes()
    .run()
    .await;
    report.assert_passed();
    let (passed, skipped) = (report.passed().count(), report.skipped().count());
    assert_eq!((passed, skipped), (11, 2), "{report:?}");
}

/// Passes every call to its tool, as the loop does without a runner.
struct PassThrough;

#[manifatura_core::async_trait]
impl manifatura_core::ToolRunner for PassThrough {
    async fn run(
        &self,
        call: &manifatura_core::ToolCall,
        tool: &manifatura_core::Tool,
        cx: manifatura_core::ToolCx,
    ) -> manifatura_core::ToolOutcome {
        tool.call(call.input.clone(), cx).await
    }
}

#[tokio::test]
async fn a_pass_through_runner_keeps_the_runner_contract() {
    let report = manifatura_testing::RunnerChecks::new(|| Arc::new(PassThrough))
        .run()
        .await;
    report.assert_passed();
    assert_eq!(report.passed().count(), 5, "{report:?}");
}
