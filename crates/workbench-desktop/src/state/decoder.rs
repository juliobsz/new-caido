//! Run each transform once, keeping the raw bytes between layers.
use super::AppState;
use gpui_kit::{App, Task};
use workbench_core::tools::codec;
pub(super) use workbench_core::tools::codec::{Entity as Escape, Format, Hash, Operation, UrlMode};

pub(super) struct Step {
    pub op: Operation,
    pub confidence: Option<f32>,
    pub output: Result<Vec<u8>, String>,
}

impl AppState {
    pub(super) fn transform(
        &self,
        source: String,
        operations: Option<Vec<(Operation, String)>>,
        cx: &App,
    ) -> Task<Result<Vec<Step>, String>> {
        cx.background_executor().spawn(async move {
            let input = source.as_bytes();
            let plan: Vec<_> = if let Some(ops) = operations {
                ops.into_iter().map(|(op, key)| (op, key, None)).collect()
            } else {
                let trace = codec::smart_decode(input, 16).map_err(|e| e.to_string())?;
                if trace.steps.is_empty() {
                    return Err("No further encoding detected.".into());
                }
                trace
                    .steps
                    .into_iter()
                    .map(|d| {
                        (
                            Operation::Decode(d.format),
                            String::new(),
                            Some(d.confidence),
                        )
                    })
                    .collect()
            };
            let mut steps = Vec::new();
            let mut bytes = input;
            let mut total = 0;
            for (op, key, confidence) in plan {
                let output = op
                    .apply(bytes, (!key.is_empty()).then_some(key.as_bytes()))
                    .map_err(|e| e.to_string())
                    .and_then(|value| {
                        total += value.len();
                        if total > codec::MAX_BYTES * 2 {
                            Err("Combined layer outputs exceed 16 MiB.".into())
                        } else {
                            Ok(value)
                        }
                    });
                steps.push(Step {
                    op,
                    confidence,
                    output,
                });
                match &steps.last().unwrap().output {
                    Ok(value) => bytes = value,
                    Err(_) => break,
                }
            }
            Ok(steps)
        })
    }
}
