//! The pool create/edit dialog and its form validation.

use dioxus::prelude::*;
use proxy_pool_core::{
    api::{EndpointSummary, PoolCreate, PoolMemberInput, PoolSummary, PoolUpdate},
    strategy::Strategy,
};

use crate::{
    api::ApiClient,
    dialogs::{Dialog, Field, FieldError, error_id, field_error},
};

/// Every strategy the select offers, in display order.
pub const STRATEGIES: [Strategy; 7] = [
    Strategy::RoundRobin,
    Strategy::Random,
    Strategy::LeastUsed,
    Strategy::Weighted,
    Strategy::Sticky,
    Strategy::Latency,
    Strategy::Session,
];

pub fn strategy_name(strategy: Strategy) -> &'static str {
    match strategy {
        Strategy::RoundRobin => "round-robin",
        Strategy::Random => "random",
        Strategy::LeastUsed => "least-used",
        Strategy::Weighted => "weighted",
        Strategy::Sticky => "sticky",
        Strategy::Latency => "latency",
        Strategy::Session => "session",
    }
}

pub fn strategy_from_str(value: &str) -> Strategy {
    match value {
        "random" => Strategy::Random,
        "least-used" => Strategy::LeastUsed,
        "weighted" => Strategy::Weighted,
        "sticky" => Strategy::Sticky,
        "latency" => Strategy::Latency,
        "session" => Strategy::Session,
        _ => Strategy::RoundRobin,
    }
}

/// One member row: whether the endpoint is in the pool, whether the member
/// is enabled, and its weight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberForm {
    pub endpoint_id: String,
    pub endpoint_name: String,
    pub included: bool,
    pub enabled: bool,
    pub weight: String,
}

impl MemberForm {
    /// A row for an endpoint that is not in the pool yet.
    pub fn candidate(endpoint_id: String, endpoint_name: String) -> Self {
        Self {
            endpoint_id,
            endpoint_name,
            included: false,
            enabled: true,
            weight: "1".into(),
        }
    }
}

/// The pool form's raw values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolForm {
    pub name: String,
    pub strategy: Strategy,
    pub sticky_window_minutes: String,
    pub enabled: bool,
    pub members: Vec<MemberForm>,
    pub edit: bool,
}

impl PoolForm {
    pub fn new(members: Vec<MemberForm>) -> Self {
        Self {
            name: String::new(),
            strategy: Strategy::RoundRobin,
            sticky_window_minutes: "30".into(),
            enabled: true,
            members,
            edit: false,
        }
    }

    /// The form for an existing pool. Rows come from the pool itself, so a
    /// member is never dropped when the endpoint list has not loaded, and the
    /// member's enabled flag is preserved.
    pub fn from_summary(pool: &PoolSummary) -> Self {
        let members = pool
            .members
            .iter()
            .map(|member| MemberForm {
                endpoint_id: member.endpoint_id.clone(),
                endpoint_name: member.endpoint_name.clone(),
                included: true,
                enabled: member.enabled,
                weight: member.weight.to_string(),
            })
            .collect();
        Self {
            name: pool.name.clone(),
            strategy: pool.strategy,
            sticky_window_minutes: pool.sticky_window_minutes.to_string(),
            enabled: pool.enabled,
            members,
            edit: true,
        }
    }

    /// The rows to show now: the form's members plus any endpoint that has
    /// loaded since the dialog opened. A late load therefore still appears.
    pub fn visible_members(&self, endpoints: &[EndpointSummary]) -> Vec<MemberForm> {
        let mut rows = self.members.clone();
        for endpoint in endpoints {
            match rows.iter_mut().find(|row| row.endpoint_id == endpoint.id) {
                Some(row) if row.endpoint_name.is_empty() => {
                    row.endpoint_name = endpoint.name.clone();
                }
                Some(_) => {}
                None => rows.push(MemberForm::candidate(
                    endpoint.id.clone(),
                    endpoint.name.clone(),
                )),
            }
        }
        rows
    }

    fn member_inputs(&self, errors: &mut Vec<FieldError>) -> Vec<PoolMemberInput> {
        let mut members = Vec::new();
        for row in self.members.iter().filter(|row| row.included) {
            let weight = match row.weight.trim().parse::<u32>() {
                Ok(0) | Err(_) => {
                    errors.push(FieldError::new(
                        "members",
                        format!("The weight for '{}' must be at least 1.", row.endpoint_name),
                    ));
                    1
                }
                Ok(weight) => weight,
            };
            members.push(PoolMemberInput {
                endpoint_id: row.endpoint_id.clone(),
                enabled: row.enabled,
                weight,
            });
        }
        members
    }

    fn window(&self, errors: &mut Vec<FieldError>) -> u64 {
        match self.sticky_window_minutes.trim().parse::<u64>() {
            Ok(window) => window,
            Err(_) => {
                errors.push(FieldError::new(
                    "sticky_window_minutes",
                    "The sticky window must be a whole number of minutes.",
                ));
                30
            }
        }
    }
}

pub fn validate_pool_create(form: &PoolForm) -> Result<PoolCreate, Vec<FieldError>> {
    let mut errors = Vec::new();
    if form.name.trim().is_empty() {
        errors.push(FieldError::new("name", "A name is required."));
    }
    let members = form.member_inputs(&mut errors);
    let sticky_window_minutes = form.window(&mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(PoolCreate {
        name: form.name.trim().to_string(),
        strategy: form.strategy,
        sticky_window_minutes,
        members,
        enabled: form.enabled,
    })
}

pub fn validate_pool_update(form: &PoolForm) -> Result<PoolUpdate, Vec<FieldError>> {
    let mut errors = Vec::new();
    if form.name.trim().is_empty() {
        errors.push(FieldError::new("name", "A name is required."));
    }
    let members = form.member_inputs(&mut errors);
    let sticky_window_minutes = form.window(&mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(PoolUpdate {
        name: Some(form.name.trim().to_string()),
        strategy: Some(form.strategy),
        sticky_window_minutes: Some(sticky_window_minutes),
        members: Some(members),
        enabled: Some(form.enabled),
    })
}

/// Includes or excludes a member row, creating it from the loaded endpoint
/// when the operator checks an endpoint that was not in the pool.
fn set_member(form: &mut Signal<PoolForm>, id: String, name: String, included: bool) {
    form.with_mut(
        |form| match form.members.iter_mut().find(|row| row.endpoint_id == id) {
            Some(row) => row.included = included,
            None => form.members.push(MemberForm {
                included,
                ..MemberForm::candidate(id, name)
            }),
        },
    );
}

/// The pool create/edit dialog; `pool` is the row being edited.
#[component]
pub fn PoolDialog(
    pool: Option<PoolSummary>,
    endpoints: Vec<EndpointSummary>,
    on_close: EventHandler<()>,
    on_saved: EventHandler<()>,
) -> Element {
    let api = use_context::<ApiClient>();
    let mut form = use_signal(|| match &pool {
        Some(found) => PoolForm::from_summary(found),
        None => PoolForm::new(Vec::new()),
    });
    let mut errors = use_signal(Vec::<FieldError>::new);
    let mut server_error = use_signal(|| None::<String>);
    let mut submitting = use_signal(|| false);
    let pool_id = pool.as_ref().map(|found| found.id.clone());
    let editing = pool_id.is_some();
    let title = if editing { "Edit pool" } else { "Add pool" };

    let submit = {
        let api = api.clone();
        let pool_id = pool_id.clone();
        move |event: FormEvent| {
            event.prevent_default();
            if submitting() {
                return;
            }
            let current = form();
            let (create, update) = match &pool_id {
                Some(_) => match validate_pool_update(&current) {
                    Ok(update) => (None, Some(update)),
                    Err(found) => {
                        errors.set(found);
                        return;
                    }
                },
                None => match validate_pool_create(&current) {
                    Ok(create) => (Some(create), None),
                    Err(found) => {
                        errors.set(found);
                        return;
                    }
                },
            };
            errors.set(Vec::new());
            server_error.set(None);
            submitting.set(true);
            let api = api.clone();
            let id = pool_id.clone();
            spawn(async move {
                let result = match (create, update) {
                    (Some(body), _) => api
                        .post::<PoolSummary, _>("/pools", &body)
                        .await
                        .map(|_| ()),
                    (None, Some(body)) => {
                        let path = format!("/pools/{}", id.unwrap_or_default());
                        api.patch::<PoolSummary, _>(&path, &body).await.map(|_| ())
                    }
                    (None, None) => Ok(()),
                };
                submitting.set(false);
                match result {
                    Ok(()) => on_saved.call(()),
                    Err(error) => server_error.set(Some(error.to_string())),
                }
            });
        }
    };

    let current = form();
    let current_errors = errors();
    let visible = current.visible_members(&endpoints);
    rsx! {
        Dialog { title, on_close,
            form { class: "form", onsubmit: submit,
                div { class: "form-grid",
                    Field {
                        label: "Name",
                        html_for: "pool-name",
                        hint: None,
                        error: field_error(&current_errors, "name").map(str::to_string),
                        input {
                            id: "pool-name",
                            class: "input",
                            aria_describedby: error_id(&current_errors, "name", "pool-name"),
                            r#type: "text",
                            required: true,
                            value: "{current.name}",
                            oninput: move |event| form.set(PoolForm { name: event.value(), ..form() }),
                        }
                    }
                    Field {
                        label: "Strategy",
                        html_for: "pool-strategy",
                        hint: None,
                        error: None,
                        select {
                            id: "pool-strategy",
                            class: "input",
                            value: strategy_name(current.strategy),
                            onchange: move |event| form.set(PoolForm { strategy: strategy_from_str(&event.value()), ..form() }),
                            for strategy in STRATEGIES {
                                option { value: strategy_name(strategy), "{strategy_name(strategy)}" }
                            }
                        }
                    }
                    Field {
                        label: "Sticky window (minutes)",
                        html_for: "pool-window",
                        hint: Some("Used by the sticky and session strategies.".into()),
                        error: field_error(&current_errors, "sticky_window_minutes").map(str::to_string),
                        input {
                            id: "pool-window",
                            class: "input mono",
                            aria_describedby: error_id(
                                &current_errors,
                                "sticky_window_minutes",
                                "pool-window",
                            ),
                            r#type: "number",
                            min: "0",
                            value: "{current.sticky_window_minutes}",
                            oninput: move |event| form.set(PoolForm { sticky_window_minutes: event.value(), ..form() }),
                        }
                    }
                }
                div { class: "field",
                    span { class: "field__label", "Members" }
                    if visible.is_empty() {
                        p { class: "field__hint", "No endpoints registered yet. Add an endpoint first." }
                    } else {
                        div { class: "member-list",
                            aria_describedby: field_error(&current_errors, "members").map(|_| "pool-members-error"),
                            for member in visible {
                                div { key: "{member.endpoint_id}", class: "member-row",
                                    label { class: "check",
                                        input {
                                            r#type: "checkbox",
                                            checked: member.included,
                                            onchange: {
                                                let id = member.endpoint_id.clone();
                                                let name = member.endpoint_name.clone();
                                                move |event| set_member(&mut form, id.clone(), name.clone(), event.checked())
                                            },
                                        }
                                        span { "{member.endpoint_name}" }
                                    }
                                    label { class: "check",
                                        input {
                                            r#type: "checkbox",
                                            checked: member.enabled,
                                            disabled: !member.included,
                                            onchange: {
                                                let id = member.endpoint_id.clone();
                                                move |event| form.with_mut(|form| {
                                                    if let Some(row) = form.members.iter_mut().find(|row| row.endpoint_id == id) {
                                                        row.enabled = event.checked();
                                                    }
                                                })
                                            },
                                        }
                                        span { class: "cell-meta", "Enabled" }
                                    }
                                    input {
                                        class: "input mono member-row__weight",
                                        r#type: "number",
                                        min: "1",
                                        aria_label: "Weight for {member.endpoint_name}",
                                        disabled: !member.included,
                                        value: "{member.weight}",
                                        oninput: {
                                            let id = member.endpoint_id.clone();
                                            move |event| form.with_mut(|form| {
                                                if let Some(row) = form.members.iter_mut().find(|row| row.endpoint_id == id) {
                                                    row.weight = event.value();
                                                }
                                            })
                                        },
                                    }
                                }
                            }
                        }
                    }
                    if let Some(error) = field_error(&current_errors, "members") {
                        p { id: "pool-members-error", class: "field-error", role: "alert", "{error}" }
                    }
                }
                label { class: "check",
                    input {
                        r#type: "checkbox",
                        checked: current.enabled,
                        onchange: move |event| form.set(PoolForm { enabled: event.checked(), ..form() }),
                    }
                    span { "Enabled" }
                }
                if let Some(message) = server_error() {
                    p { class: "field-error", role: "alert", "{message}" }
                }
                div { class: "dialog__footer",
                    button {
                        r#type: "button",
                        class: "button",
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                    button {
                        r#type: "submit",
                        class: "button button--primary",
                        disabled: submitting(),
                        if submitting() { "Saving..." } else if editing { "Save pool" } else { "Add pool" }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, included: bool, weight: &str) -> MemberForm {
        MemberForm {
            endpoint_id: format!("ep_{name}"),
            endpoint_name: name.into(),
            included,
            enabled: true,
            weight: weight.into(),
        }
    }

    fn endpoint(name: &str) -> EndpointSummary {
        EndpointSummary {
            id: format!("ep_{name}"),
            name: name.into(),
            kind: proxy_pool_core::config::EndpointKind::Cloudflare,
            endpoint: format!("https://{name}.example"),
            capabilities: Vec::new(),
            allowed_origins: Vec::new(),
            enabled: true,
            health: "unknown".into(),
            in_flight: 0,
            attempts: 0,
            successes: 0,
            failures: 0,
            latency_ms: None,
            has_token: true,
            has_pass: false,
        }
    }

    fn pool() -> PoolSummary {
        PoolSummary {
            id: "pool_0123456789abcdef".into(),
            name: "default".into(),
            strategy: Strategy::RoundRobin,
            sticky_window_minutes: 30,
            enabled: true,
            members: vec![
                proxy_pool_core::api::PoolMemberSummary {
                    endpoint_id: "ep_primary".into(),
                    endpoint_name: String::new(),
                    enabled: false,
                    weight: 2,
                },
                proxy_pool_core::api::PoolMemberSummary {
                    endpoint_id: "ep_spare".into(),
                    endpoint_name: "spare".into(),
                    enabled: true,
                    weight: 1,
                },
            ],
        }
    }

    #[test]
    fn a_pool_edit_preserves_member_enabled_flags() {
        let form = PoolForm::from_summary(&pool());
        let update = validate_pool_update(&form).expect("a valid update");
        let members = update.members.expect("members are sent");
        assert_eq!(members.len(), 2, "every stored member is kept");
        let primary = members
            .iter()
            .find(|member| member.endpoint_id == "ep_primary")
            .expect("the primary member");
        assert!(
            !primary.enabled,
            "a disabled member is not silently re-enabled"
        );
        assert!(members[1].enabled);
    }

    #[test]
    fn member_rows_appear_when_the_endpoints_load_late() {
        let form = PoolForm::from_summary(&pool());
        // Before the endpoint list loads, the stored members are still rows.
        let before = form.visible_members(&[]);
        assert_eq!(before.len(), 2);
        assert_eq!(before[0].endpoint_name, "", "the name is unknown yet");
        // The list resolves later: names fill in and a new endpoint appears.
        let after = form.visible_members(&[endpoint("primary"), endpoint("extra")]);
        assert_eq!(after.len(), 3);
        assert_eq!(after[0].endpoint_name, "primary");
        assert!(
            after
                .iter()
                .any(|row| row.endpoint_id == "ep_extra" && !row.included),
            "a newly loaded endpoint is offered, unchecked"
        );
    }

    #[test]
    fn a_pool_member_weight_must_be_at_least_one() {
        let form = PoolForm {
            name: "default".into(),
            members: vec![member("primary", true, "0")],
            ..PoolForm::new(Vec::new())
        };
        let errors = validate_pool_create(&form).expect_err("a zero weight is rejected");
        assert!(
            errors.iter().any(|error| error.field == "members"),
            "{errors:?}"
        );
    }

    #[test]
    fn a_pool_keeps_only_the_checked_members() {
        let form = PoolForm {
            name: "default".into(),
            members: vec![member("primary", true, "2"), member("spare", false, "1")],
            ..PoolForm::new(Vec::new())
        };
        let create = validate_pool_create(&form).expect("a valid pool");
        assert_eq!(create.members.len(), 1);
        assert_eq!(create.members[0].endpoint_id, "ep_primary");
        assert_eq!(create.members[0].weight, 2);
    }
}
