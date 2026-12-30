# Documentation Structure

This directory contains comprehensive documentation for the `common` crate, organized by topic for easy navigation.

## File Organization

### Core Documentation

| File | Size | Purpose |
|------|------|---------|
| [`README.md`](README.md) | ~7.4 KB | Main index with overview, quick start, and architecture context |
| [`overview.md`](overview.md) | ~9 KB | How `common` fits into the Barbican/Citadel architecture |
| [`models.md`](models.md) | ~8 KB | Shared data model: inboxes, statuses, progress, errors |
| [`api.md`](api.md) | ~5 KB | Barbican ↔ Citadel wire types (`common::api`) and how to change them safely |
| [`infrastructure.md`](infrastructure.md) | ~10 KB | Shared utilities: config, DB, error, metrics, middleware |
| [`auth.md`](auth.md) | ~14 KB | JWT/Keycloak auth: prefixed `AuthConfig`, `build_auth_state`, service-to-service tokens |
| [`service-integration.md`](service-integration.md) | ~9 KB | Barbican ↔ Citadel contract: ownership, flows, timeouts, progress, failure codes |
| [`development.md`](development.md) | ~8 KB | Workspace setup, build, test, style, container image, contributing |
| [`testing.md`](testing.md) | ~8 KB | Test utilities and conventions |

### Module Files

| File | Purpose |
|------|---------|
| [`mod.rs`](mod.rs) | Rust module documentation |
| [`STRUCTURE.md`](STRUCTURE.md) | This file - documentation organization |

## Documentation Hierarchy

```
common/src/docs/
│
├── README.md                    # Main entry point
│   ├── Quick Start
│   ├── Architecture Overview
│   ├── Module Structure
│   ├── How Services Use common
│   └── Links to all other docs
│
├── overview.md                  # Position within the system
│   ├── Role in the Architecture
│   ├── Ownership Boundary
│   ├── Module-by-Module Overview
│   ├── Consumption by Services
│   └── Dependencies & Policy
│
├── api.md                       # Barbican ↔ Citadel wire types
│   ├── The Rule
│   ├── Type Reference
│   ├── Contract Tests
│   └── Changing a Wire Type
│
├── models.md                    # Shared data model
│   ├── InboxDB
│   ├── InboxStatus (lifecycle)
│   ├── InboxProgress
│   ├── InboxError
│   └── CreateInbox
│
├── infrastructure.md            # Shared utilities
│   ├── Storage Abstraction (InboxStore, MongoInboxStore)
│   ├── Error Handling (AppError, AppJson)
│   ├── Configuration & Logging
│   ├── Database Helpers
│   ├── Metrics
│   └── HTTP Middleware
│
├── auth.md                      # Authentication (feature `auth`)
│   ├── Access Tokens, Token Validation, Rejections
│   ├── Loading Configuration (from_env_prefixed / from_lookup)
│   ├── Environment Variables ({PREFIX}_KEYCLOAK_*, ...)
│   ├── Derived URLs, Validation Rules
│   ├── build_auth_state, Role Checks
│   ├── Service-to-service tokens (ServiceTokenSource / ServiceTokenProvider)
│   └── Operational Recommendations, Troubleshooting
│
├── service-integration.md       # Barbican ↔ Citadel contract
│   ├── Ownership, Operation Flows
│   ├── Client Disconnects, Timeout Budget
│   └── Progress Reports, Failure Codes
│
├── development.md               # Workspace guide
│   ├── Prerequisites, Building, Running Tests, Feature Flags
│   ├── Code Style, Debugging, Common Issues
│   └── Container Image, Contributing
│
├── testing.md                   # Test utilities
│   ├── Signed test tokens and mock Keycloak
│   ├── Builders
│   ├── Fixtures & Helpers
│   ├── Mock Store
│   ├── Unit Test Conventions
│   └── Integration Tests
│
└── mod.rs                       # Rust module documentation
```

## How to Use This Documentation

### For New Developers

1. Start with [`README.md`](README.md) for an overview of what `common` is
2. Read [`overview.md`](overview.md) to understand how it fits into the system
3. Read [`models.md`](models.md) to learn the shared inbox vocabulary
4. Refer to [`infrastructure.md`](infrastructure.md) when writing service code
5. Follow [`testing.md`](testing.md) when adding tests

### For Barbican/Citadel Contributors

1. Read [`models.md`](models.md) before touching inbox types
2. Read [`testing.md`](testing.md) to reuse the builders/fixtures/mock store
3. Update [`infrastructure.md`](infrastructure.md) if you change shared utilities

### For Architects

1. Read [`overview.md`](overview.md) for the ownership boundary, and [Design Decisions](../../../DESIGN_GOALS.md#8-design-decisions) for the reasons
2. Read [`models.md`](models.md) for the shared state vocabulary
3. Cross-reference with the service docs for the full picture

## Cross-References

### Related Topics

- **Inbox Lifecycle** → See [`models.md`](models.md#inboxstatus) and [`barbican/src/docs/state-machine.md`](../../../barbican/src/docs/state-machine.md)
- **Storage Abstraction** → See [`infrastructure.md`](infrastructure.md#storage-abstraction) and [`overview.md`](overview.md#how-the-services-consume-common)
- **Error Handling** → See [`infrastructure.md`](infrastructure.md#error-handling)
- **Authentication / Keycloak env vars** → See [`auth.md`](auth.md)
- **How the services work together** → See [`service-integration.md`](service-integration.md)
- **Building and contributing** → See [`development.md`](development.md)
- **Testing** → See [`testing.md`](testing.md) and the per-module `src/tests/` files

### Related Service Documentation

- **Barbican** → [`barbican/src/docs/README.md`](../../../barbican/src/docs/README.md)
- **Citadel** → [`citadel/src/docs/README.md`](../../../citadel/src/docs/README.md)

## Documentation Standards

These rules apply to the docs of **every crate**.

### Where to Document

- **One place per fact.** Link to it from everywhere else.
- What both services share (auth, wire types, the data model, the contract between the services, tooling) is documented here in `common`.
- What only one service does is documented in that service: its routes and roles, its variables, its handlers and jobs.
- Decisions and their reasons are only in [`DESIGN_GOALS.md`](../../../DESIGN_GOALS.md#8-design-decisions).

### Markdown Format

- Use ATX-style headers (`#`, `##`, `###`)
- Include a table of contents for documents > 50 lines
- Use fenced code blocks with language specification
- Include relative links to other documentation files
- Add "See also" sections at the end of each document
- Mark behavior that does not exist yet as **"Planned"**

### Code Examples

- Show complete, working examples when possible
- Include error handling
- Use realistic data values
- Annotate complex sections with comments

### Diagrams

- Use ASCII art for simple flow, state and sequence diagrams
- Show component relationships

### Review Process

1. Change the document that owns the fact
2. Update the crate's `README.md`, `STRUCTURE.md` and `mod.rs` when adding a file
3. Run `cargo doc --package <crate> --no-deps` to verify Rustdoc links
4. Test any code examples
5. Check that relative links and anchors still resolve

## Maintaining Documentation

### When to Update

- **Adding/changing a shared type** → Update [`models.md`](models.md)
- **Adding/changing a shared utility** → Update [`infrastructure.md`](infrastructure.md)
- **Changing auth config, JWT validation or auth middleware** → Update [`auth.md`](auth.md)
- **Changing the module layout** → Update [`overview.md`](overview.md) and [`README.md`](README.md)
- **Changing how the services call each other** (order, timeouts, failure codes) → Update [`service-integration.md`](service-integration.md)
- **Changing build, CI or image tooling** → Update [`development.md`](development.md)
- **Changing test utilities** → Update [`testing.md`](testing.md)
- **Adding a new file** → Update this file, `README.md`, and `mod.rs`

## Version Information

- **Documentation Version**: 1.0
- **Last Updated**: 2026-11-24
- **Common Version**: 0.0.0
- **Rust Edition**: 2024

---

*For questions or issues with documentation, please refer to the project's AGENTS.md or open an issue in the repository.*
