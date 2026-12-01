## ADDED Requirements

### Requirement: Declare typed read-only portals

Definition version `2026-12-02` SHALL accept a definition-level `portals` list in each finite
callable Flow and MUST NOT require a declaration node. Compilation SHALL inject one canonical
synthetic `%portal` source. Each portal SHALL have a unique nonblank name and a port type descriptor,
and MAY declare a compatible `default` literal. The source SHALL expose typed outputs without startup
inputs or an intrinsic index, and MUST NOT be authored, receive dependencies, or own executable
children.

#### Scenario: Declare a portal with a default

- **WHEN** a portal declares an object type and a default literal
- **THEN** the definition is valid and `%portal` exposes the default when no value is supplied
- **AND** a default that conflicts with the declared type fails preparation

#### Scenario: Reject invalid declarations

- **WHEN** portals are empty or duplicated, a name is blank, or a node uses the reserved source ID or kind
- **THEN** preparation fails before any node executes
- **AND** descriptor and type failures retain their typed sources

### Requirement: Inherit host-supplied values without forwarding

The host SHALL supply portal values through the execution context before invoking the root Flow. A
nested call MUST inherit the caller's values automatically, without a forwarding parameter,
configuration field, or extra node. A nested call that installs its own map SHALL replace the
inherited map entirely rather than merging it.

#### Scenario: Call a portal-reading child from an unaware parent

- **WHEN** a parent Flow with no portal declaration calls a child that reads `%portal.compaction`
- **THEN** the child observes the host-supplied value
- **AND** the parent's definition is unchanged by the feature

#### Scenario: Execute without any supplied value

- **WHEN** a required portal has no supplied value and no default
- **THEN** the source skips that output and a reader that requires it fails explicitly
- **AND** unrelated portal outputs remain usable

### Requirement: Validate values before publication

Supplied values SHALL be validated against the declared type before the source publishes them. Values
MUST retain native JSON types and secret metadata. Portals MUST remain read-only: no assignment kind
SHALL target them, and they MUST NOT change Loop frames or observation paths.

#### Scenario: Reject a mistyped supplied value

- **WHEN** a host supplies a string for an object-typed portal
- **THEN** execution fails naming the portal and its declared type
- **AND** no downstream node observes a partially published source

### Requirement: Freeze and gate the declaration

Compiled graphs and generated runners SHALL retain the portal source, types, and defaults without
reconstructing them from provider labels. `%portal` SHALL be reserved against plugin registration,
container bodies and streaming instances MUST reject the field, and earlier definition versions
SHALL reject it.

#### Scenario: Replay a compiled graph

- **WHEN** a compiled portal Flow is instantiated again with a different supplied value
- **THEN** validation uses the stored declaration and execution observes the new value

#### Scenario: Reject an unsupported owner

- **WHEN** a Loop body or a streaming Flow declares portals, or a definition uses an earlier version
- **THEN** preparation fails with a diagnostic naming the required version or owner
