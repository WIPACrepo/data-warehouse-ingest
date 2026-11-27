//! The fixed role model (Keycloak client roles of each service).
//!
//! Every route group states the roles it accepts, in the router, with
//! [`AuthMiddlewareState::requiring`](crate::auth::AuthMiddlewareState::requiring).
//! Handlers do not check roles themselves: a route cannot be added without
//! choosing its roles, and there is one place to read who may do what.
//!
//! | Role | Grants |
//! |------|--------|
//! | `read` | read routes (`GET`) |
//! | `write` | write routes (`POST`/`DELETE` of the user API), and read routes |
//! | `admin` | everything of the service, always (checked by the middleware) |
//!
//! Services may add their own roles for their own route groups (Barbican's
//! internal routes accept only `citadel`). The names are fixed on purpose:
//! a configurable list cannot express "read vs write", and used to let a
//! `read` user through to the write routes.

/// Role for read routes.
pub const READ: &str = "read";
/// Role for write routes (implies read).
pub const WRITE: &str = "write";
/// Role that passes every route of its service.
pub const ADMIN: &str = "admin";

/// Roles accepted on read routes (`admin` always passes).
pub const READERS: &[&str] = &[READ, WRITE];
/// Roles accepted on write routes (`admin` always passes).
pub const WRITERS: &[&str] = &[WRITE];
/// No role besides `admin` (operator-only routes).
pub const ADMINS: &[&str] = &[];
