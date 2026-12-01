use crate::{
    CompiledGraph, DefinitionId, PORTAL_SOURCE_ID, PortalScopeRelations, ValueType,
    WorkflowPortalDefinition,
};
use snafu::{ResultExt, Snafu, ensure};
use std::collections::BTreeMap;

/// Build the portal scope record for a Flow's authored definition-level portals.
///
/// A portal is a read-only value supplied by the host or an ancestor Flow. Unlike
/// root variables it has no writes and no initial state; `default` only applies
/// when no provider supplies the value.
pub fn portal_scope(
    portals: &[WorkflowPortalDefinition],
    input: DefinitionId,
) -> Result<PortalScopeRelations, WorkflowPortalsError> {
    let mut values = BTreeMap::new();
    let mut defaults = BTreeMap::new();
    for portal in portals {
        let value_type =
            ValueType::parse_descriptor(&portal.value_type).context(PortalTypeSnafu {
                portal: &portal.name,
            })?;
        ensure!(
            values.insert(portal.name.clone(), value_type).is_none(),
            DuplicatePortalSnafu {
                portal: &portal.name
            }
        );
        if let Some(default) = &portal.default {
            defaults.insert(portal.name.clone(), default.clone());
        }
    }
    let scope = PortalScopeRelations {
        input,
        values,
        defaults,
    };
    scope.validate_values()?;
    Ok(scope)
}

#[derive(Debug, Snafu)]
pub enum WorkflowPortalsError {
    #[snafu(display("workflow portals require a finite callable Flow at version 2026-12-02"))]
    UnsupportedScope,
    #[snafu(display("compiled portals require both a declaration and a portal relation"))]
    DeclarationMismatch,
    #[snafu(display("workflow portals require a canonical synthetic %portal source"))]
    InvalidSource,
    #[snafu(display("the portal source cannot own a child graph or another instruction"))]
    ConflictingRole,
    #[snafu(display("the portal source cannot have incoming dependencies"))]
    IncomingDependency,
    #[snafu(display("portals must not be empty"))]
    EmptyPortals,
    #[snafu(display("invalid portal name `{portal}`"))]
    InvalidPortalName { portal: String },
    #[snafu(display("duplicate portal `{portal}`"))]
    DuplicatePortal { portal: String },
    #[snafu(display("portal `{portal}`: {source}"))]
    PortalType {
        portal: String,
        source: crate::TypeDescriptorError,
    },
    #[snafu(display("portal `{portal}`: {source}"))]
    PortalDepth {
        portal: String,
        source: crate::TypeDepthError,
    },
    #[snafu(display("default values must name declared portals"))]
    DefaultNames,
    #[snafu(display("default value for portal `{portal}`: {source}"))]
    DefaultValue {
        portal: String,
        source: crate::TypeMismatch,
    },
}

impl CompiledGraph {
    /// Check the same frozen portal contract before execution and provider-free inspection.
    pub fn validate_portals(&self) -> Result<(), WorkflowPortalsError> {
        let definition = &self.definition;
        let portals = match (&self.relations.portals, definition.portals.is_empty()) {
            (None, true) => return Ok(()),
            (Some(portals), false) => portals,
            _ => return DeclarationMismatchSnafu.fail(),
        };
        ensure!(
            self.relations.is_callable()
                && definition.execution.is_none()
                && definition.version.supports_workflow_portals(),
            UnsupportedScopeSnafu
        );
        let id = &portals.input;
        ensure!(
            id.as_str() == PORTAL_SOURCE_ID
                && definition.nodes.iter().any(|node| {
                    node.id == *id
                        && node.kind == PORTAL_SOURCE_ID
                        && node
                            .config
                            .as_object()
                            .is_some_and(serde_json::Map::is_empty)
                }),
            InvalidSourceSnafu
        );
        ensure!(
            !self.children.contains_key(id)
                && !self.relations.router_writes.contains_key(id)
                && self
                    .relations
                    .root
                    .as_ref()
                    .is_none_or(|root| { root.input != *id && !root.writes.contains_key(id) }),
            ConflictingRoleSnafu
        );
        ensure!(
            !definition.edges.iter().any(|edge| edge.to_node == *id)
                && !definition
                    .control_edges
                    .iter()
                    .any(|edge| edge.to_node == *id)
                && !definition
                    .order_edges
                    .iter()
                    .any(|edge| edge.to_node == *id),
            IncomingDependencySnafu
        );
        portals.validate_values()
    }
}

impl PortalScopeRelations {
    /// Validate the stored schema independently of authoring syntax or providers.
    pub fn validate_values(&self) -> Result<(), WorkflowPortalsError> {
        ensure!(!self.values.is_empty(), EmptyPortalsSnafu);
        ensure!(
            self.defaults
                .keys()
                .all(|portal| self.values.contains_key(portal)),
            DefaultNamesSnafu
        );
        for (portal, value_type) in &self.values {
            ensure!(!portal.trim().is_empty(), InvalidPortalNameSnafu { portal });
            value_type
                .check_depth()
                .context(PortalDepthSnafu { portal })?;
            if let Some(default) = self.defaults.get(portal) {
                value_type
                    .validate_value(default)
                    .context(DefaultValueSnafu { portal })?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn definition(
        name: &str,
        value_type: ValueType,
        default: Option<serde_json::Value>,
    ) -> WorkflowPortalDefinition {
        WorkflowPortalDefinition {
            name: name.into(),
            value_type: serde_json::to_value(value_type).unwrap(),
            default,
        }
    }

    #[test]
    fn declarations_keep_typed_defaults_and_reject_duplicates() {
        let scope = portal_scope(
            &[
                definition("policy", ValueType::Object, Some(json!({"enabled": true}))),
                definition(
                    "trace",
                    ValueType::Nullable(Box::new(ValueType::String)),
                    None,
                ),
            ],
            "%portal".into(),
        )
        .unwrap();
        assert_eq!(scope.values["policy"], ValueType::Object);
        assert_eq!(scope.defaults["policy"], json!({"enabled": true}));
        assert!(!scope.defaults.contains_key("trace"));

        let duplicate = portal_scope(
            &[
                definition("policy", ValueType::Object, None),
                definition("policy", ValueType::Object, None),
            ],
            "%portal".into(),
        );
        assert!(matches!(
            duplicate,
            Err(WorkflowPortalsError::DuplicatePortal { .. })
        ));
    }

    #[test]
    fn defaults_must_match_their_declared_type() {
        let error = portal_scope(
            &[definition("policy", ValueType::Object, Some(json!("text")))],
            "%portal".into(),
        );
        assert!(matches!(
            error,
            Err(WorkflowPortalsError::DefaultValue { .. })
        ));
        let null_default = portal_scope(
            &[definition("policy", ValueType::Object, Some(json!(null)))],
            "%portal".into(),
        );
        assert!(matches!(
            null_default,
            Err(WorkflowPortalsError::DefaultValue { .. })
        ));
    }

    #[test]
    fn scope_validation_rejects_empty_blank_unknown_defaults_and_excessive_depth() {
        assert!(matches!(
            portal_scope(&[], "%portal".into()),
            Err(WorkflowPortalsError::EmptyPortals)
        ));
        assert!(matches!(
            portal_scope(
                &[definition("  ", ValueType::Object, None)],
                "%portal".into()
            ),
            Err(WorkflowPortalsError::InvalidPortalName { .. })
        ));
        assert!(matches!(
            portal_scope(
                &[WorkflowPortalDefinition {
                    name: "policy".into(),
                    value_type: json!("unknown"),
                    default: None,
                }],
                "%portal".into(),
            ),
            Err(WorkflowPortalsError::PortalType { .. })
        ));

        let mut scope = portal_scope(
            &[definition("policy", ValueType::Object, None)],
            "%portal".into(),
        )
        .unwrap();
        scope.defaults.insert("undeclared".into(), json!({}));
        assert!(matches!(
            scope.validate_values(),
            Err(WorkflowPortalsError::DefaultNames)
        ));

        let mut deep = ValueType::String;
        for _ in 0..ValueType::MAX_DEPTH {
            deep = ValueType::List(Box::new(deep));
        }
        let deep_scope = PortalScopeRelations {
            input: "%portal".into(),
            values: BTreeMap::from([("nested".into(), deep)]),
            defaults: BTreeMap::new(),
        };
        assert!(matches!(
            deep_scope.validate_values(),
            Err(WorkflowPortalsError::PortalDepth { .. })
        ));
    }
}
