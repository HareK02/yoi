// Synthetic public read observations shared by parser, DOM and HTTP UI fixtures.
// They are not Backend persistence/recovery evidence.
import type { RecordingJobObservation } from "../src/lib/workspace/memory/journal-api.ts";

export const finalizingJob: RecordingJobObservation = {
  job_id: "job-latest-retained-0001",
  state: "finalizing",
  attempt_id: "attempt-0001",
  attempt: 1,
  attempt_state: "completed",
  result_accepted: true,
  application: "applied",
  cleanup_state: "executing",
  input_disposition: "available",
  failure: null,
  cleanup_failure: null,
  result_handling: null,
};
export const failedJob: RecordingJobObservation = {
  ...finalizingJob,
  state: "failed",
  attempt_state: "failed",
  result_accepted: false,
  application: null,
  cleanup_state: "failed",
  failure: {
    state: "known",
    domain: "execution",
    reason: "timeout",
    explanation:
      "The recording attempt timed out. Retained input remains available.",
  },
  cleanup_failure: {
    state: "known",
    domain: "cleanup",
    reason: "execution_unconfirmed",
    explanation: "Execution termination has not been confirmed.",
  },
};
export const notRequiredJob: RecordingJobObservation = {
  ...finalizingJob,
  state: "completed",
  application: "not_required",
  cleanup_state: "completed",
  input_disposition: "reclaimed",
};
