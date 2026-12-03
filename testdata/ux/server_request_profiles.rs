//! Raw capability fixtures shared by the in-process server and default-client legs of #13376.

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Inline {
    Absent,
    Static,
    Dynamic,
}

pub(super) struct Profile {
    pub id: &'static str,
    pub capabilities: &'static str,
    pub diagnostic_refresh: bool,
    pub inline: Inline,
}

pub(super) fn inline_registration() -> serde_json::Value {
    serde_json::json!({
        "id": "perl-inlineCompletion",
        "method": "textDocument/inlineCompletion",
        "registerOptions": { "documentSelector": [{"language": "perl"}, {"language": "perl5"}] }
    })
}

pub(super) const PROFILES: &[Profile; 8] = &[
    Profile {
        id: "compatibility-true-inline-dynamic",
        capabilities: r#"{"workspace":{"diagnostic":{"refreshSupport":true}},"textDocument":{"inlineCompletion":{"dynamicRegistration":true}}}"#,
        diagnostic_refresh: true,
        inline: Inline::Dynamic,
    },
    Profile {
        id: "empty",
        capabilities: r#"{}"#,
        diagnostic_refresh: false,
        inline: Inline::Absent,
    },
    Profile {
        id: "preferred-true-inline-static",
        capabilities: r#"{"workspace":{"diagnostics":{"refreshSupport":true}},"textDocument":{"inlineCompletion":{}}}"#,
        diagnostic_refresh: true,
        inline: Inline::Static,
    },
    Profile {
        id: "preferred-false-inline-false",
        capabilities: r#"{"workspace":{"diagnostics":{"refreshSupport":false}},"textDocument":{"inlineCompletion":{"dynamicRegistration":false}}}"#,
        diagnostic_refresh: false,
        inline: Inline::Static,
    },
    Profile {
        id: "compatibility-false-inline-unknown",
        capabilities: r#"{"workspace":{"diagnostic":{"refreshSupport":false}},"textDocument":{"inlineCompletion":{"futureRegistration":true}}}"#,
        diagnostic_refresh: false,
        inline: Inline::Static,
    },
    Profile {
        id: "preferred-false-compatibility-true",
        capabilities: r#"{"workspace":{"diagnostics":{"refreshSupport":false},"diagnostic":{"refreshSupport":true}},"textDocument":{"inlineCompletion":{"dynamicRegistration":true}}}"#,
        diagnostic_refresh: false,
        inline: Inline::Dynamic,
    },
    Profile {
        id: "preferred-malformed-compatibility-true",
        capabilities: r#"{"workspace":{"diagnostics":{"refreshSupport":"yes"},"diagnostic":{"refreshSupport":true}},"textDocument":{"inlineCompletion":{"dynamicRegistration":"true"}}}"#,
        diagnostic_refresh: false,
        inline: Inline::Static,
    },
    Profile {
        id: "preferred-true-compatibility-false",
        capabilities: r#"{"workspace":{"diagnostics":{"refreshSupport":true},"diagnostic":{"refreshSupport":false}}}"#,
        diagnostic_refresh: true,
        inline: Inline::Absent,
    },
];
