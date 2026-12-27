//! Natural-language file management, kept apart from computer control.
//!
//! [`access`] decides what may be touched, [`search`] and [`docs`] find and
//! read, [`create`] writes new documents, [`ops`] runs typed changes with
//! undo, [`plan`] turns model replies into those types and [`assistant`]
//! runs one request. Nothing here lets a model name a path or run a command.
pub mod access;
pub mod assistant;
pub mod create;
pub mod docs;
pub mod media;
pub mod ops;
pub mod plan;
pub mod search;
