use std::path::Path;

use fl_core::agent::{AgentRole, RegisterAgentArgs};
use fl_core::{AgentRegistry, At};

pub fn seed_supervisor(store: &Path, name: &str, project: &str, role: AgentRole) {
    assert!(role.has_review_authority());
    fl_store::open_store(store)
        .unwrap()
        .register_agent(RegisterAgentArgs {
            display_name: name.into(),
            email: None,
            project: project.into(),
            role,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(1),
            by: "owner".into(),
        })
        .unwrap();
}
