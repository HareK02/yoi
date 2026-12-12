//! Domain result receivers run after common execution completion. Their durable
//! delivery failures never rewrite the execution outcome or reacquire its key.
use super::*;

pub(super) fn consume(api: &WorkspaceApi, job_id: &str, attempt_id: &str) -> Result<()> {
    let Some(receipt) =
        api.config_store
            .job_result_handling(api.workspace_id(), job_id, attempt_id)?
    else {
        return Ok(());
    };
    if receipt.state == "completed" {
        return Ok(());
    }
    let job = api
        .store
        .get_backend_job(api.workspace_id(), job_id)?
        .ok_or_else(|| Error::Store("Result receiver Job missing".into()))?;
    let attempt = api
        .store
        .get_backend_job_attempt(api.workspace_id(), job_id, attempt_id)?
        .ok_or_else(|| Error::Store("Result receiver attempt missing".into()))?;
    if !attempt.state.terminal() || attempt.input_digest != job.input_digest {
        return Err(Error::RepositoryConflict(
            "Result receiver identity is not terminal".into(),
        ));
    }
    let result = if job.request.grants.subjektiv_journal.is_some() {
        subjektiv_journal::receive_execution_result(api, &job, &attempt)
    } else if job.request.grants.subjektiv_consolidation.is_some() {
        subjektiv_job::receive_execution_result(api, &job, &attempt)
    } else {
        Ok(())
    };
    match result {
        Ok(()) => api.config_store.finish_job_result_handling(
            api.workspace_id(),
            job_id,
            attempt_id,
            None,
            &Utc::now().to_rfc3339(),
        ),
        Err(error) => {
            api.config_store.finish_job_result_handling(api.workspace_id(), job_id, attempt_id, Some("Domain result handling failed; original outcome and input remain available to the receiver"), &Utc::now().to_rfc3339())?;
            Err(error)
        }
    }
}

pub(super) fn schedule(api: &WorkspaceApi, job: &str, attempt: &str) {
    let key = format!("result-receiver:{attempt}");
    if !api
        .backend_job_recovery
        .running
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key.clone())
    {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        api.backend_job_recovery
            .running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);
        return;
    };
    let api = api.clone();
    let job = job.to_owned();
    let attempt = attempt.to_owned();
    runtime.spawn(async move {
        let worker = api.clone();
        let admission = api.backend_job_recovery.step_admission.lock().await;
        if !api.backend_job_recovery.stopping.load(Ordering::Acquire) {
            let result = match api.host_executors.host() {
                Ok(executor) => executor.run(move || consume(&worker, &job, &attempt)).await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                tracing::warn!(%error, "Job result remains owned by its domain receiver, independently of execution completion");
            }
        }
        drop(admission);
        api.backend_job_recovery.running.lock().unwrap_or_else(|p|p.into_inner()).remove(&key);
        api.backend_job_recovery.changed.notify_waiters();
    });
}

pub(super) fn recover(api: &WorkspaceApi) -> Result<()> {
    let mut after: Option<(String, String)> = None;
    loop {
        let page = api.config_store.pending_job_results(
            api.workspace_id(),
            after.as_ref().map(|(j, a)| (j.as_str(), a.as_str())),
            100,
        )?;
        for row in &page {
            schedule(api, &row.job_id, &row.attempt_id);
        }
        if page.len() < 100 {
            return Ok(());
        }
        after = page
            .last()
            .map(|r| (r.job_id.clone(), r.attempt_id.clone()));
    }
}
