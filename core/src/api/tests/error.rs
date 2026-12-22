use super::*;
use crate::error::SpectraBridgeError;

/// A request with no endpoint to ask is missing configuration, which the
/// caller mends by adding one: a front end words it as a refusal and offers
/// no retry. An endpoint that does not answer is the network's failure.
#[test]
fn no_endpoint_is_refused_and_a_provider_failure_is_not() {
    match SpectraBridgeError::from(ApiError::NoEndpoint) {
        SpectraBridgeError::InvalidInput { reason } => {
            assert_eq!(
                reason.template,
                "No endpoint serves this request. Add one for this network."
            );
            assert!(reason.args.is_empty());
        }
        other => panic!("no endpoint read as {other:?}"),
    }
    for failure in [
        ApiError::Transport("operation timed out".into()),
        ApiError::Status {
            status: 503,
            body: "unavailable".into(),
        },
    ] {
        assert!(
            matches!(
                SpectraBridgeError::from(failure.clone()),
                SpectraBridgeError::Network { .. }
            ),
            "{failure:?}"
        );
    }
}

/// A service's words are shown on one line, bounded and in quotation marks
/// they cannot close; the error keeps the body as it came for an adapter to
/// read.
#[test]
fn a_services_words_are_shown_bounded_and_as_its_own() {
    let status = |body: &str| ApiError::Status {
        status: 400,
        body: body.into(),
    };
    assert_eq!(
        status(" bad\r\n\n\u{1b}[31m \"address\"\u{202e}\u{200b}\0 ").to_string(),
        "HTTP 400: \"bad [31m 'address'\""
    );
    assert_eq!(status("").to_string(), "HTTP 400: no reason given");
    let long = "é".repeat(5000);
    assert_eq!(
        status(&long).to_string(),
        format!("HTTP 400: \"{}…\"", "é".repeat(300))
    );
    assert!(matches!(status(&long), ApiError::Status { body, .. } if body == long));
    for error in [
        ApiError::Transport(long.clone()),
        ApiError::Decode(long.clone()),
        ApiError::Rejected(long.clone()),
        ApiError::WrongNetwork(long.clone()),
        ApiError::InvalidInput(long.clone()),
    ] {
        assert_eq!(error.to_string(), format!("{}…", "é".repeat(600)));
    }
    // The export carries what is shown, not what came.
    let SpectraBridgeError::Failure { reason } = ApiError::rejected("no\n\nfunds").into() else {
        panic!("not a failure");
    };
    assert_eq!(reason.template, "no funds");
}
