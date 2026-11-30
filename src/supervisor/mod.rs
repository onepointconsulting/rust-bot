//! Bot Mode supervisor: many isolated rust-bot gateways ("Bots") behind one address.
//!
//! Each Bot is an ordinary rust-bot instance in its own folder, run as its own
//! `rust-bot gateway --supervised` process on a loopback port. The supervisor
//! (`rust-bot bots serve`) starts and stops those processes, lists them, and
//! forwards each request to the Bot named in its path (`/bots/<name>/...`). It
//! keeps no per-client state: the client decides which Bot it talks to.
//!
//! The bots root on disk is the source of truth (see `docs/plans/bot-mode-supervisor.md`):
//!
//! ```text
//! <root>/supervisor.json          port, maxBots, firstBotPort
//! <root>/credentials/*.pem        JWT key pair shared by every Bot (single sign-on)
//! <root>/users.json               login registry shared by every Bot
//! <root>/templates/<t>.json       approved templates for HTTP create
//! <root>/.trash/<name>-<time>/    soft-deleted Bots
//! <root>/<name>/bot.json          the Bot's manifest
//! <root>/<name>/.rust-bot/        the Bot's instance: config.json, workspace, logs
//! ```
//!
//! Modules:
//! - [`registry`]: manifests, supervisor settings, folder layout, port allocation.
//! - [`create`]: turning a template config into a Bot's own config.
//! - [`lifecycle`]: create, enable, disable and delete, shared by the CLI and HTTP API.
//! - [`reconcile`]: which processes to start or stop so they match the disk.
//! - [`process`]: running, restarting and stopping one Bot's gateway process.
//! - [`auth`]: supervisor-admin and chat tokens for the supervisor's own routes.
//! - [`proxy`]: forwarding HTTP and WebSocket traffic to a Bot's gateway.
//! - [`server`]: the HTTP server that ties it together (`serve`).

pub mod auth;
pub mod create;
pub mod lifecycle;
pub mod process;
pub mod proxy;
pub mod reconcile;
pub mod registry;
pub mod server;
