//! Worker removal observes the target before it can plan retention. Only a
//! canonical request correlation crosses this boundary, never a removal ID.
use api_macros::http::ApiBoundary;
use error_contract::{Browser, Budget, DecodeFailure, FailureFacts, project_failure};
pub use protocol::control_failure::RemovalLookup;
use protocol::control_failure::RuntimeControlCause;
use runtime_api::control_failure::ControlBoundary;

pub(super) fn status(lookup: RemovalLookup) -> u16 {
    ControlBoundary.classify(&lookup.cause).status.code()
}

pub fn problem(lookup: RemovalLookup) -> api_macros::HttpErrorResponse {
    let facts = FailureFacts::new(lookup).expect("closed removal lookup");
    let projected = project_failure::<Browser, _>(&facts, &()).expect("bounded lookup context");
    api_macros::http::problem_response(&projected, &ControlBoundary, "", Budget::new(16384, 16384))
        .expect("closed removal lookup fits control budget")
        .into()
}

pub fn decode(body: &[u8], status: u16, media: &str) -> Option<RemovalLookup> {
    let DecodeFailure::Known(received) =
        error_contract::problem::decode_problem_details::<RuntimeControlCause>(
            body,
            status,
            media,
            &ControlBoundary,
            Budget::new(16384, 16384),
        )
    else {
        return None;
    };
    RemovalLookup::from_received(received.facts())
}
