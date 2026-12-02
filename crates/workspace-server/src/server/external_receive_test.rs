//! Per-grant scheduling gates exercise receipt ownership without changing authorization.
use super::*;

#[derive(Default)]
pub(super) struct ReceiveGate {
    grant: String,
    pub(super) received: tokio::sync::Notify,
    pub(super) decision: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
    pub(super) heartbeat: tokio::sync::Notify,
    pub(super) selected: std::sync::atomic::AtomicBool,
    pub(super) cancelled: std::sync::atomic::AtomicBool,
    received_once: std::sync::atomic::AtomicBool,
}

static GATES: std::sync::LazyLock<Mutex<HashMap<String, std::sync::Weak<ReceiveGate>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn install(grant: &str) -> Arc<ReceiveGate> {
    let gate = Arc::new(ReceiveGate {
        grant: grant.into(),
        received: Default::default(),
        decision: Default::default(),
        release: Default::default(),
        heartbeat: Default::default(),
        selected: Default::default(),
        cancelled: Default::default(),
        received_once: Default::default(),
    });
    assert!(
        GATES
            .lock()
            .unwrap()
            .insert(grant.into(), Arc::downgrade(&gate))
            .is_none()
    );
    gate
}

impl Drop for ReceiveGate {
    fn drop(&mut self) {
        GATES.lock().unwrap().remove(&self.grant);
    }
}

fn get(grant: &str) -> Option<Arc<ReceiveGate>> {
    GATES
        .lock()
        .unwrap()
        .get(grant)
        .and_then(std::sync::Weak::upgrade)
}

struct Held(Arc<ReceiveGate>, bool);
impl Drop for Held {
    fn drop(&mut self) {
        if !self.1 {
            self.0.cancelled.store(true, Ordering::Release);
            self.0.decision.notify_one();
        }
    }
}

pub(super) fn selected(grant: &str) {
    if let Some(gate) = get(grant) {
        gate.selected.store(true, Ordering::Release);
        gate.decision.notify_one();
    }
}

pub(super) async fn received(grant: &str) {
    if let Some(gate) = get(grant) {
        if gate.received_once.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut held = Held(gate.clone(), false);
        gate.received.notify_one();
        gate.release.notified().await;
        held.1 = true;
    }
}

pub(super) async fn before_heartbeat(grant: &str) {
    if let Some(gate) = get(grant) {
        gate.heartbeat.notified().await;
    }
}
