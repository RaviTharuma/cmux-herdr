//! cmux-herdr runtime library.
//!
//! Modules mirror the former `bridge/cmux_herdr_*.py` responsibilities. The
//! binary target is intentionally a thin exit-code adapter around [`cli::run`].

pub mod api;
pub mod bridge;
pub mod cli;
pub mod cmux_listing;
pub mod control;
pub mod divider;
pub mod divider_sync;
pub mod engine;
pub mod event_stream;
pub mod guarded_ssh;
pub mod handoff;
pub mod host;
pub mod impose;
pub mod io;
pub mod layout;
pub mod layout_sync;
pub mod lifecycle;
pub mod live;
pub mod machine;
pub mod machine_commands;
pub mod machine_group;
pub mod machine_link;
pub mod machine_list;
pub mod machine_record;
pub mod machine_server;
pub mod machine_watch;
pub mod mirror;
pub mod model;
pub mod plain_shell;
pub mod pump;
pub mod rail;
pub mod session;
pub mod sidebar;
pub mod socket;
pub mod state;
pub mod status;
pub mod update;
pub mod version;
pub mod viewer_writer;
pub mod viewers;
