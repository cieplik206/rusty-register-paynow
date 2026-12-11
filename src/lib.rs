//! Paynow (mBank) payments for Rusty Register: one redirect to the Paynow paywall, or BLIK
//! Level 0, card and pay-by-link as three checkout methods. Off until `PAYNOW_ENABLED` is set.
//!
//! ```no_run
//! # use laravel::Application;
//! Application::configure().with_providers(|providers| {
//!     providers.add(rusty_register::RustyRegisterServiceProvider);
//!     providers.add(rusty_register_paynow::PaynowServiceProvider);
//! });
//! ```

pub mod client;
pub mod config;
pub mod http;
pub mod jobs;
pub mod lang;
pub mod methods;
pub mod models;
pub mod payments;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;
use laravel::http::middleware::{PreventRequestForgery, Throttle};
use rusty_register::http::middleware::shop::shop;

pub use config::PaynowConfig;

laravel::db::migrations!(fn migrations = "database/migrations");

/// Registers the Paynow methods with checkout, and the plugin's tables, pages, notification
/// endpoint, views, assets and BLIK worker.
pub struct PaynowServiceProvider;

impl ServiceProvider for PaynowServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        app.discover(env!("CARGO_CRATE_NAME"));
        app.migrations().add(migrations());
        app.views().namespace("paynow", laravel::embed!("resources/views"));
        app.routing().assets("paynow", laravel::embed!("public"));

        app.routing().web(|route| {
            route.middleware(shop).group(|route| {
                route.get("/paynow/pay/{reference}", http::payments::show);
                route
                    .post("/paynow/pay/{reference}", http::payment_attempts::store)
                    .middleware(Throttle::per_minute(12).bucket("paynow-attempts"));
                route.get("/paynow/return/{reference}", http::payment_returns::show);
            });
            route
                .post("/paynow/notifications", http::notifications::store)
                .without_middleware::<PreventRequestForgery>();
        });

        methods::register(app);
    }
}
