use crate::{DefinitionId, PortalScopeRelations, ValueType, WorkflowPortalDefinition};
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
}
