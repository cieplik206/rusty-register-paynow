//! The plugin installed in a storefront of the pinned core, on PostgreSQL, paying through a local
//! Paynow over HTTP (`mock`). Every scenario goes through the storefront's own checkout.

mod mock;
mod support;

mod availability;
mod blik;
mod checkout;
mod notifications;
mod retries;
