# Documentation Structure

This directory contains comprehensive documentation for the Barbican crate, organized by topic for easy navigation.

## File Organization

### Core Documentation

| File | Size | Purpose |
|------|------|---------|
| [`README.md`](README.md) | 5.9 KB | Main index with quick start guide and overview |
| [`architecture.md`](architecture.md) | 14 KB | System architecture, component diagram, module structure |
| [`api-reference.md`](api-reference.md) | 7.4 KB | Complete HTTP API endpoint documentation |
| [`state-machine.md`](state-machine.md) | 12 KB | Inbox lifecycle, states, and transition rules |
| [`authentication.md`](authentication.md) | 7 KB | Roles per route, inbox ownership, service accounts |
| [`citadel-integration.md`](citadel-integration.md) | 15 KB | Triggers, retries and error mapping towards Citadel |
| [`configuration.md`](configuration.md) | 15 KB | Environment variables and settings |
| [`development.md`](development.md) | 11 KB | Running, testing, and extending Barbican |

### Module Files

| File | Purpose |
|------|---------|
| [`mod.rs`](mod.rs) | Rust module documentation |
| [`STRUCTURE.md`](STRUCTURE.md) | This file - documentation organization |

## Documentation Hierarchy

```
barbican/src/docs/
│
├── README.md                    # Main entry point
│   ├── Quick Start
│   ├── Architecture Overview
│   ├── Module Structure
│   └── Links to all other docs
│
├── architecture.md              # System design
│   ├── High-Level Architecture
│   ├── Component Flow
│   ├── Module Structure
│   ├── Data Flow
│   ├── Scalability Considerations
│   └── Security Architecture
│
├── api-reference.md             # API documentation
│   ├── External Endpoints
│   ├── Internal Endpoints
│   ├── Authentication
│   ├── Health Endpoints (/health, /ready)
│   ├── Error Responses
│   └── Rate Limiting
│
├── state-machine.md             # Inbox lifecycle
│   ├── State Descriptions
│   ├── Transition Diagram
│   ├── Action-Based Transitions
│   └── Optimistic Locking
│
├── authentication.md            # Security
│   ├── Role-Based Access Control
│   ├── Inbox Ownership
│   └── Service Accounts, Startup Wiring
│
├── citadel-integration.md       # Backend coordination
│   ├── Automatic Triggers
│   ├── Progress Reporting
│   ├── Service-to-Service Communication
│   └── Error Handling
│
├── configuration.md             # Settings
│   ├── Required Configuration
│   ├── Environment Variables (service: Config; auth: AuthConfig;
│   │   Citadel token: ServiceTokenSource)
│   ├── Citadel service token
│   ├── Example Configurations
│   └── Validation Rules
│
├── development.md               # Developer guide
│   ├── Running Locally
│   ├── Testing
│   ├── Adding Features
│   └── Deployment
│
└── mod.rs                       # Rust module documentation
```

## How to Use This Documentation

### For New Developers

1. Start with [`README.md`](README.md) for overview
2. Read [`architecture.md`](architecture.md) to understand system design
3. Follow [`development.md`](development.md) to set up your environment
4. Reference [`api-reference.md`](api-reference.md) for endpoint details

### For API Consumers

1. Review [`api-reference.md`](api-reference.md) for endpoint documentation
2. Understand [`authentication.md`](authentication.md) for JWT requirements
3. Study [`state-machine.md`](state-machine.md) for inbox lifecycle

### For Operators

1. Consult [`configuration.md`](configuration.md) for environment setup
2. Review [`citadel-integration.md`](citadel-integration.md) for service coordination
3. Reference [`development.md`](development.md) for deployment guidance

### For Architects

1. Read [`architecture.md`](architecture.md) for system design
2. Study [`state-machine.md`](state-machine.md) for lifecycle design

## Cross-References

### Related Topics

- **Authentication** → See [`authentication.md`](authentication.md) and [`api-reference.md`](api-reference.md#authentication)
- **State Transitions** → See [`state-machine.md`](state-machine.md) and [`api-reference.md`](api-reference.md#internal-api-endpoints)
- **Citadel Integration** → See [`citadel-integration.md`](citadel-integration.md) and [`architecture.md`](architecture.md#component-flow)
- **Configuration** → See [`configuration.md`](configuration.md) and [`development.md`](development.md#running-locally)

### Design Documents

- **Shared behaviour** (auth, integration contract, tooling) → [common docs](../../../common/src/docs/README.md)
- **Design decisions** → [Design Decisions](../../../DESIGN_GOALS.md#8-design-decisions)

## Documentation Standards

Format, review process and the rule for what belongs in `common` are the same
for every crate: see
[common: Documentation Standards](../../../common/src/docs/STRUCTURE.md#documentation-standards).

## Maintaining Documentation

### When to Update

- Adding new endpoints → Update [`api-reference.md`](api-reference.md)
- Changing configuration → Update [`configuration.md`](configuration.md)
- Modifying the state machine → Update [`state-machine.md`](state-machine.md) and [`api-reference.md`](api-reference.md)
- Adding features → Update [`development.md`](development.md) and relevant docs
- Changing architecture → Update [`architecture.md`](architecture.md)

## Version Information

- **Documentation Version**: 1.0
- **Last Updated**: 2026-08-17
- **Barbican Version**: 0.0.0
- **Rust Edition**: 2024

---

*For questions or issues with documentation, please refer to the project's AGENTS.md or open an issue in the repository.*
