//! net/mod.rs
//! localhost HTTP 포트 (앞단, 관리, OTLP 수집, API 게이트웨이) 와 공용 서버 루프.

pub mod admin;
pub mod common;
pub mod front;
pub mod gateway;
pub mod otlp;
