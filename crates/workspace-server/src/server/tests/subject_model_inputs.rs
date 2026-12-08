//! Model-boundary observations for the connected Subject fixture. Keep every
//! request, including intervening Notify/other-Worker turns; a read cursor is not
//! the identity of a submitted activation. No prompt bodies enter diagnostics.
use super::*;
use agen::llm_client::{Item, Request};

#[derive(Clone)]
pub(super) struct ModelInput {
    pub(super) segment: Option<String>,
    pub(super) items: Vec<Item>,
}
impl ModelInput {
    pub(super) fn text(&self) -> String {
        format!("{:?}", self.items)
    }
}

#[derive(Default)]
struct InputLog {
    requests: Mutex<Vec<ModelInput>>,
    changed: tokio::sync::Notify,
}

#[derive(Clone)]
pub(super) struct ModelInputRecorder(Arc<InputLog>);
impl ModelInputRecorder {
    pub(super) fn record(&self, request: &Request) {
        let mut requests = self.0.requests.lock().unwrap();
        assert!(
            requests.len() < 128,
            "bounded fixture request history exceeded"
        );
        requests.push(ModelInput {
            segment: request.cache_key.clone(),
            items: request.items.clone(),
        });
        drop(requests);
        self.0.changed.notify_waiters();
    }
}

pub(super) struct ModelInputs {
    recorder: ModelInputRecorder,
    next: usize,
}
impl ModelInputs {
    pub(super) fn new() -> (ModelInputRecorder, Self) {
        let recorder = ModelInputRecorder(Arc::default());
        (recorder.clone(), Self { recorder, next: 0 })
    }

    pub(super) fn len(&self) -> usize {
        self.recorder.0.requests.lock().unwrap().len()
    }

    pub(super) fn since(&self, after: usize) -> Vec<ModelInput> {
        self.recorder.0.requests.lock().unwrap()[after..].to_vec()
    }

    // Sequential reads remain useful where the test explicitly controls all
    // producers. They never delete observations needed for identity-based reads.
    pub(super) fn try_recv(&mut self) -> std::result::Result<String, ()> {
        let input = self
            .recorder
            .0
            .requests
            .lock()
            .unwrap()
            .get(self.next)
            .cloned();
        input
            .map(|input| {
                self.next += 1;
                input.text()
            })
            .ok_or(())
    }

    pub(super) async fn recv(&mut self) -> Option<String> {
        loop {
            let log = self.recorder.0.clone();
            let changed = log.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Ok(input) = self.try_recv() {
                return Some(input);
            }
            changed.await;
        }
    }

    pub(super) async fn matching(
        &mut self,
        after: usize,
        matches: impl Fn(&ModelInput) -> bool,
    ) -> ModelInput {
        loop {
            let log = self.recorder.0.clone();
            let changed = log.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let found = log
                .requests
                .lock()
                .unwrap()
                .iter()
                .enumerate()
                .skip(after)
                .find(|(_, input)| matches(input))
                .map(|(index, input)| (index, input.clone()));
            if let Some((index, input)) = found {
                self.next = self.next.max(index + 1);
                return input;
            }
            changed.await;
        }
    }

    pub(super) async fn activation(
        &mut self,
        after: usize,
        segment: &str,
        history: &[Item],
    ) -> ModelInput {
        assert!(
            !history.is_empty(),
            "activation must have committed history"
        );
        self.matching(after, |input| {
            input.segment.as_deref() == Some(segment) && input.items.starts_with(history)
        })
        .await
    }
}

#[tokio::test]
async fn activation_selection_retains_other_turns_and_rejects_stale_or_missing_input() {
    let (recorder, mut inputs) = ModelInputs::new();
    let old = Request::new().user("same marker");
    let history = vec![
        Item::user_message("same marker"),
        Item::assistant_message("old reply"),
        Item::user_message("same marker"),
    ];
    let record = |segment: &str, items: Vec<Item>| {
        let mut request = Request::new().items(items);
        request.cache_key = Some(segment.into());
        recorder.record(&request);
    };
    record("current", history.clone());
    let after = inputs.len();
    record("other-worker", history.clone());
    record("old-segment", history.clone());
    record("current", old.items);
    assert!(
        tokio::time::timeout(
            Duration::from_millis(20),
            inputs.activation(after, "current", &history)
        )
        .await
        .is_err()
    );
    let notify = Item::user_message("intervening notification");
    record("current", vec![notify.clone()]);
    record("current", history.clone());
    let selected = inputs.activation(after, "current", &history).await;
    assert_eq!(selected.items, history);
    assert_eq!(
        inputs.since(after).len(),
        5,
        "nonmatching requests stay retained"
    );
    assert_eq!(inputs.since(after)[3].items, vec![notify]);
    // The reverse schedule also selects the explicit activation without draining
    // a later notification or accepting an earlier repeated marker.
    let next = inputs.len();
    record("current", history.clone());
    record("current", vec![Item::user_message("later notification")]);
    assert_eq!(
        inputs.activation(next, "current", &history).await.items,
        history
    );
    assert_eq!(inputs.since(next).len(), 2);
}
