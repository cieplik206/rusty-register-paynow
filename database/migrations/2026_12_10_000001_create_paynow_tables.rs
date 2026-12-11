use laravel::db::{Transaction, col};

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("paynow_payments", |table| {
            table.id();
            table.integer("order_id").unique();
            table.foreign(["order_id"]).references("orders", ["id"]).cascade_on_delete();
            table.string("method").length(32);
            table.string("profile").length(16);
            table.string("reference").length(80).unique();
            table.big_integer("amount");
            table.string("currency").length(3);
            table.string("state").length(16).default("awaiting");
            table.big_integer("current_attempt_id").nullable();
            table.big_integer("paid_attempt_id").nullable().unique();
            table.timestamp("paid_at").nullable();
            table.timestamps();
            table.check("paynow_payments_state_check", col("state").is_in(["awaiting", "paid"]));
            table.check("paynow_payments_amount_check", col("amount").ge(1));
        })
        .await?;

    tx.schema()
        .create("paynow_attempts", |table| {
            table.id();
            table.foreign_id("payment_id").references("paynow_payments").cascade_on_delete();
            table.integer("order_id").index();
            table.integer("number");
            table.string("external_id").length(100).index();
            table.big_integer("recovered_from_id").nullable();
            table.string("idempotency_key").length(45).unique();
            table.big_integer("method_id").nullable();
            table.string("operator_payment_id").length(32).nullable().unique();
            table.string("status").length(16);
            table.text("redirect_url").nullable();
            table.timestamp("status_at").nullable();
            table.timestamps();
            table.unique(["payment_id", "number"]);
            table.check("paynow_attempts_status_check", col("status").is_in([
                "sending", "uncertain", "refused", "failed", "new", "pending", "confirmed", "rejected", "error",
                "expired", "abandoned",
            ]));
        })
        .await?;

    tx.schema()
        .create("paynow_notifications", |table| {
            table.id();
            table.big_integer("attempt_id").nullable().index();
            table.integer("order_id").nullable().index();
            table.string("operator_payment_id").length(32);
            table.string("external_id").length(100);
            table.string("status").length(16);
            table.string("signed_with").length(16).nullable();
            table.string("outcome").length(32);
            table.timestamps();
        })
        .await
}
