//! The pool create/edit dialog and its form validation.

use dioxus::prelude::*;
use proxy_pool_core::{
    api::{EndpointSummary, PoolCreate, PoolMemberInput, PoolSummary, PoolUpdate},
    strategy::Strategy,
};

use crate::{
    api::ApiClient,
    dialogs::{Dialog, Field, FieldError, field_error},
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

/// One member row: whether the endpoint is in the pool, and its weight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberForm {
    pub endpoint_id: String,
    pub endpoint_name: String,
    pub included: bool,
    pub weight: String,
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

    pub fn from_summary(pool: &PoolSummary, endpoints: &[MemberForm]) -> Self {
        let members = endpoints
            .iter()
            .map(|row| {
                let member = pool
                    .members
                    .iter()
                    .find(|member| member.endpoint_id == row.endpoint_id);
                MemberForm {
                    endpoint_id: row.endpoint_id.clone(),
                    endpoint_name: row.endpoint_name.clone(),
                    included: member.is_some(),
                    weight: member
                        .map(|member| member.weight.to_string())
                        .unwrap_or_else(|| "1".into()),
                }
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
                enabled: true,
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

/// The pool create/edit dialog; `pool` is the row being edited.
#[component]
pub fn PoolDialog(
    pool: Option<PoolSummary>,
    endpoints: Vec<EndpointSummary>,
    on_close: EventHandler<()>,
    on_saved: EventHandler<()>,
) -> Element {
    let api = use_context::<ApiClient>();
    let rows: Vec<MemberForm> = endpoints
        .iter()
        .map(|endpoint| MemberForm {
            endpoint_id: endpoint.id.clone(),
            endpoint_name: endpoint.name.clone(),
            included: false,
            weight: "1".into(),
        })
        .collect();
    let mut form = use_signal(|| match &pool {
        Some(found) => PoolForm::from_summary(found, &rows),
        None => PoolForm::new(rows),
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
                            r#type: "number",
                            min: "0",
                            value: "{current.sticky_window_minutes}",
                            oninput: move |event| form.set(PoolForm { sticky_window_minutes: event.value(), ..form() }),
                        }
                    }
                }
                div { class: "field",
                    span { class: "field__label", "Members" }
                    if current.members.is_empty() {
                        p { class: "field__hint", "No endpoints registered yet. Add an endpoint first." }
                    } else {
                        div { class: "member-list",
                            for (index, member) in current.members.iter().enumerate() {
                                div { key: "{member.endpoint_id}", class: "member-row",
                                    label { class: "check",
                                        input {
                                            r#type: "checkbox",
                                            checked: member.included,
                                            onchange: move |event| form.with_mut(|form| form.members[index].included = event.checked()),
                                        }
                                        span { "{member.endpoint_name}" }
                                    }
                                    input {
                                        class: "input mono member-row__weight",
                                        r#type: "number",
                                        min: "1",
                                        aria_label: "Weight for {member.endpoint_name}",
                                        disabled: !member.included,
                                        value: "{member.weight}",
                                        oninput: move |event| form.with_mut(|form| form.members[index].weight = event.value()),
                                    }
                                }
                            }
                        }
                    }
                    if let Some(error) = field_error(&current_errors, "members") {
                        p { class: "field-error", role: "alert", "{error}" }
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
            weight: weight.into(),
        }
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
