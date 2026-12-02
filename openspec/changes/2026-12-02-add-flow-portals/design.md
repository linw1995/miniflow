## Scope ownership

`portals` is a definition-level list of `{name, type, default?}` values, not a node. Each callable
Flow declares exactly the portals it reads, which makes the declaration the interface a host or test
must satisfy. Lowering injects the synthetic `%portal` source with the canonical ID and kind, so
readers keep using ordinary `{node, port}` references. The source exposes typed output ports, no
inputs, and no intrinsic index. It is not authored, cannot receive dependencies, and cannot own
children.

Portals are inherited, not owned. The execution context carries one immutable map; `fork_body`,
`fork_stream`, `fork_domain`, and `inherit_invocation` copy it. `run_call` therefore gives every
child the caller's values without touching argument binding, the child input schema, or the caller's
variables. A nested call installs a complete map rather than merging, so a child never observes a
partially shadowed ancestor.

## Supply and defaults

The host installs values before invoking the root Flow. No authored configuration participates, so a
middle Flow needs no forwarding parameter and no extra line. A declared portal with no supplied value
publishes its `default` when present; otherwise the source marks that output skipped and the reader
fails with the portal name and source. Defaults are ordinary literals validated at preparation time;
supplied values are validated against the declared type before publication.

Absence is deliberate rather than an error in the source itself: a Flow may declare a portal that
only one branch reads, and a skipped source output keeps unrelated outputs usable. Downstream
`$ref` resolution already reports skipped producers, so no new failure path is required.

## Determinism and boundaries

Portal values are part of the invocation environment, like stdin or cancellation, not of the Flow
definition. Compiled graphs freeze the declaration, types, and defaults, so artifact replay validates
the same contract without re-entering authoring lowering. Values themselves are never frozen; a host
may supply different ones per invocation.

Portals add no Loop frame, no write instruction, and no observation ancestry. They require a finite
callable Flow: container bodies and streaming roots cannot declare them, and the synthetic source
cannot be an isolated node target. A streaming root can carry host values to a finite callable descendant. `%portal` is reserved against plugin
registration, and earlier definition versions reject the field.

## Deferred providers

A Flow that needs to override a value for its own children would need per-call configuration with
reference validation and explicit dependency ordering. That is a separate change; the current
version keeps a single host-supplied map and therefore no ordering questions.
