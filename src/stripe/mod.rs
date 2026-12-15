use stripe::StripeError;
use stripe_payment::payment_link::{
    AdjustableQuantityParams, AfterCompletionConfirmationPageParams, CompletedSessionsParams,
    CreatePaymentLink, CreatePaymentLinkAfterCompletion, CreatePaymentLinkAfterCompletionType,
    CreatePaymentLinkLineItems, CreatePaymentLinkManagedPayments,
    CreatePaymentLinkSubscriptionData, RestrictionsParams,
};
use stripe_shared::PaymentLinkSubmitType;

use crate::DiscordUserId;

const MAX_USER_GUILDS: i64 = 200;
const USER_ID_META_KEY: &str = "discord_user_id";
const PRICE_ID: &str = "price_1UmxvvPnLWtubPf8zOUWpSTX";

pub async fn create_payment_link(
    stripe: &stripe::Client,
    user_id: DiscordUserId,
) -> Result<String, StripeError> {
    let link = CreatePaymentLink::new(vec![CreatePaymentLinkLineItems {
        quantity: 2,
        price_data: None,
        price: Some(PRICE_ID.into()),
        adjustable_quantity: Some(AdjustableQuantityParams {
            enabled: true,
            minimum: Some(2),
            maximum: Some(MAX_USER_GUILDS),
        }),
    }])
    .after_completion(CreatePaymentLinkAfterCompletion {
        redirect: None,
        type_: CreatePaymentLinkAfterCompletionType::HostedConfirmation,
        hosted_confirmation: Some(AfterCompletionConfirmationPageParams {
            custom_message: Some("Thank you for subscribing! Please wait up to an hour and run \"/premium activate\" to enable.".into()),
        }),
    })
    .inactive_message("Please run the command again to retrieve a new link!")
    .managed_payments(CreatePaymentLinkManagedPayments {
        enabled: Some(true),
    })
    .submit_type(PaymentLinkSubmitType::Subscribe)
    .restrictions(RestrictionsParams {
        completed_sessions: CompletedSessionsParams { limit: 1 },
    })
    .subscription_data(CreatePaymentLinkSubscriptionData {
        description: None,
        trial_settings: None,
        invoice_settings: None,
        trial_period_days: None,
        metadata: Some([(USER_ID_META_KEY.to_string(), user_id.to_string())].into()),
    })
    .send(stripe)
    .await?;

    Ok(link.url)
}
