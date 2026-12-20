// Copyright (C) 2026 PDG Global Limited (Hong Kong)
// SPDX-License-Identifier: AGPL-3.0-or-later
//
// This file is part of rCommerce.
//
// rCommerce is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published
// by the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// rCommerce is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with rCommerce.  If not, see <https://www.gnu.org/licenses/>.

//! Email Template System
//!
//! This module provides HTML email templates for various notification types.
//! It uses the existing template system with the invoice.html as the base design.

use crate::notification::templates::escape_html;
use crate::notification::{
    i18n,
    templates::{NotificationTemplate, TemplateVariables},
    Notification, NotificationChannel,
};
use crate::Result;
use rust_decimal::Decimal;
use uuid::Uuid;

/// What a cart reminder says
#[derive(Debug, Clone)]
pub struct CartReminderMail<'a> {
    pub recipient: &'a str,
    pub customer_name: &'a str,
    pub locale: &'a str,
    pub currency: &'a str,
    /// The lines shown, at today's prices (VAT included when `vat_included`)
    pub lines: &'a [crate::services::cart_reminders::ReminderLine],
    /// Lines not shown
    pub more: i64,
    pub total: Decimal,
    pub vat_included: bool,
    pub cart_url: &'a str,
    pub unsubscribe_url: &'a str,
}

/// Email template types
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailTemplateType {
    OrderConfirmation,
    AdminNewOrder,
    OrderShipped,
    PaymentFailed,
    PaymentSuccessful,
    SubscriptionCreated,
    SubscriptionRenewal,
    SubscriptionCancelled,
    DunningFirst,
    DunningRetry,
    DunningFinal,
    Welcome,
    PasswordReset,
    AbandonedCart,
}

impl EmailTemplateType {
    pub fn template_id(&self) -> &'static str {
        match self {
            EmailTemplateType::OrderConfirmation => "order_confirmation_html",
            EmailTemplateType::AdminNewOrder => "admin_new_order_html",
            EmailTemplateType::OrderShipped => "order_shipped_html",
            EmailTemplateType::PaymentFailed => "payment_failed_html",
            EmailTemplateType::PaymentSuccessful => "payment_successful_html",
            EmailTemplateType::SubscriptionCreated => "subscription_created_html",
            EmailTemplateType::SubscriptionRenewal => "subscription_renewal_html",
            EmailTemplateType::SubscriptionCancelled => "subscription_cancelled_html",
            EmailTemplateType::DunningFirst => "dunning_first_html",
            EmailTemplateType::DunningRetry => "dunning_retry_html",
            EmailTemplateType::DunningFinal => "dunning_final_html",
            EmailTemplateType::Welcome => "welcome_html",
            EmailTemplateType::PasswordReset => "password_reset_html",
            EmailTemplateType::AbandonedCart => "abandoned_cart_html",
        }
    }
}

/// Order confirmation email parameters
#[derive(Debug, Clone)]
pub struct OrderConfirmationParams<'a> {
    /// Recipient email address
    pub recipient_email: &'a str,
    /// Customer name
    pub customer_name: &'a str,
    /// Order number
    pub order_number: &'a str,
    /// Language of the e-mail (see [`i18n::pick_locale`])
    pub locale: &'a str,
    /// Currency code of every amount (`EUR`)
    pub currency: &'a str,
    /// Order date
    pub order_date: chrono::NaiveDate,
    /// Order total
    pub order_total: Decimal,
    /// Subtotal before shipping/tax
    pub subtotal: Decimal,
    /// Discount total; zero = no discount row
    pub discount_total: Decimal,
    /// Coupon code that produced the discount, if any
    pub discount_code: Option<&'a str>,
    /// Shipping cost
    pub shipping_total: Decimal,
    /// Shipping method label (may be empty)
    pub shipping_method: &'a str,
    /// Tax total; zero = no tax row
    pub tax_total: Decimal,
    /// Order items
    pub items: &'a [OrderItem],
    /// Shipping address
    pub shipping_address: &'a Address,
    /// Billing address
    pub billing_address: &'a Address,
    /// Store branding for the email shell (logo header / contact footer)
    pub branding: &'a crate::config::BrandingConfig,
}

/// Factory for creating email notifications from templates
pub struct EmailNotificationFactory;

impl EmailNotificationFactory {
    /// Create an order confirmation email
    pub fn order_confirmation(params: OrderConfirmationParams<'_>) -> Result<Notification> {
        let template =
            NotificationTemplate::load_localized("order_confirmation_html", params.locale)?;
        let locale = template.locale.clone();
        let money = |amount: Decimal| i18n::money(&locale, amount, params.currency);

        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", params.customer_name);
        vars.insert("order_number", params.order_number);
        vars.insert("order_date", i18n::date(&locale, params.order_date));
        vars.insert("order_total", money(params.order_total));
        vars.insert("subtotal", money(params.subtotal));
        vars.insert("shipping_cost", money(params.shipping_total));
        vars.insert("shipping_method", params.shipping_method);
        vars.insert("tax", money(params.tax_total));
        vars.insert("company_name", &params.branding.name);
        vars.insert("support_email", &params.branding.support_email);

        // Tax row is omitted entirely when no tax was charged
        if !params.tax_total.is_zero() {
            let tax_row = format!(
                "<tr><td style=\"padding:4px 0;font-size:13px;color:#666666;\">{}</td><td align=\"right\" style=\"padding:4px 0;font-size:13px;color:#1a1a1a;\">{}</td></tr>",
                i18n::text(&locale, "common", "tax"),
                money(params.tax_total)
            );
            vars.insert("tax_row", tax_row);
        } else {
            vars.insert("tax_row", "");
        }
        Self::insert_discount(&mut vars, &params, &locale);

        let items_html = Self::format_order_items_in(params.items, &locale, params.currency);
        vars.insert("items", &items_html);

        // Format addresses
        vars.insert(
            "shipping_address",
            Self::format_address(params.shipping_address),
        );
        vars.insert(
            "billing_address",
            Self::format_address(params.billing_address),
        );

        Self::create_notification(params.recipient_email, &template, vars, params.branding)
    }

    /// The discount row and text line: shown as a negative amount, labelled
    /// with the coupon code when known; empty without a discount
    fn insert_discount(
        vars: &mut TemplateVariables,
        params: &OrderConfirmationParams<'_>,
        locale: &str,
    ) {
        if params.discount_total <= Decimal::ZERO {
            vars.insert("discount_row", "");
            vars.insert("discount_line", "");
            return;
        }
        let label = match params.discount_code {
            Some(code) if !code.is_empty() => {
                i18n::text(locale, "common", "discount_code").replace("{code}", code)
            }
            _ => i18n::text(locale, "common", "discount"),
        };
        let amount = i18n::money(locale, params.discount_total, params.currency);
        let discount_row = format!(
            "<tr><td style=\"padding:4px 0;font-size:13px;color:#666666;\">{}</td><td align=\"right\" style=\"padding:4px 0;font-size:13px;color:#059669;\">-{amount}</td></tr>",
            escape_html(&label)
        );
        vars.insert("discount_row", discount_row);
        vars.insert("discount_line", format!("{label}: -{amount}\n"));
    }

    /// Create a payment failed email (dunning)
    pub fn payment_failed(
        recipient_email: &str,
        customer_name: &str,
        order_number: &str,
        amount: &str,
        attempt_number: i32,
        max_attempts: i32,
        next_retry_date: Option<&str>,
        branding: &crate::config::BrandingConfig,
    ) -> Result<Notification> {
        let template_id = if attempt_number == 1 {
            "dunning_first_html"
        } else if attempt_number >= max_attempts - 1 {
            "dunning_final_html"
        } else {
            "dunning_retry_html"
        };

        let template = NotificationTemplate::load(template_id)?;

        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", customer_name);
        vars.insert("order_number", order_number);
        vars.insert("amount", amount);
        vars.insert("attempt_number", attempt_number.to_string());
        vars.insert("max_attempts", max_attempts.to_string());
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);

        if let Some(date) = next_retry_date {
            vars.insert("next_retry_date", date);
        }
        let site = branding.site_url.trim_end_matches('/');
        vars.insert("retry_url", format!("{site}/account/orders"));
        vars.insert("update_payment_url", format!("{site}/account/orders"));
        vars.insert("contact_support_url", format!("{site}/contact-us"));

        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// Create a subscription confirmation email
    pub fn subscription_created(
        recipient_email: &str,
        customer_name: &str,
        subscription_id: &str,
        plan_name: &str,
        amount: &str,
        interval: &str,
        next_billing_date: &str,
        branding: &crate::config::BrandingConfig,
    ) -> Result<Notification> {
        let template = NotificationTemplate::load("subscription_created_html")?;

        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", customer_name);
        vars.insert("subscription_id", subscription_id);
        vars.insert("plan_name", plan_name);
        vars.insert("amount", amount);
        vars.insert("interval", interval);
        vars.insert("next_billing_date", next_billing_date);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);

        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// Create a welcome email for new customers
    pub fn welcome(
        recipient_email: &str,
        customer_name: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let template = NotificationTemplate::load_localized("welcome_html", locale)?;

        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", customer_name);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);
        let site = branding.site_url.trim_end_matches('/');
        vars.insert("login_url", format!("{site}/account/login"));
        vars.insert("shop_url", format!("{site}/products"));

        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// Create the e-mail asking a new customer to confirm their address;
    /// `expires_in` is written in the e-mail's language (see [`i18n::hours`])
    pub fn verification(
        recipient_email: &str,
        customer_name: &str,
        verification_url: &str,
        expires_in: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let template = NotificationTemplate::load_localized("verify_email_html", locale)?;

        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", customer_name);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);
        vars.insert("verification_url", verification_url);
        vars.insert("expires_in", expires_in);
        vars.insert("accent_color", &branding.accent_color);

        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// Create a password reset email
    pub fn password_reset(
        recipient_email: &str,
        customer_name: &str,
        reset_token: &str,
        reset_url: &str,
        expires_in: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let template = NotificationTemplate::load_localized("password_reset_html", locale)?;

        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", customer_name);
        vars.insert("reset_url", reset_url);
        vars.insert("reset_token", reset_token);
        vars.insert("expires_in", expires_in);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);
        vars.insert("accent_color", &branding.accent_color);

        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// Tell an account's owner that its sign-in methods changed. `change` is one of
    /// `two_factor::events::NOTIFIED`: a factor added or removed, a recovery code
    /// used, new recovery codes, an admin reset. `when` is already written out.
    pub fn security_notice(
        recipient_email: &str,
        customer_name: &str,
        change: &str,
        when: &str,
        security_url: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        if !crate::services::two_factor::events::NOTIFIED.contains(&change) {
            return Err(crate::Error::validation(
                "Not a change the owner is told about",
            ));
        }
        let template = NotificationTemplate::load_localized("security_notice_html", locale)?;
        let text = |part: &str| {
            let key = format!("{change}_{part}");
            i18n::text(&template.locale, "security_notice", &key)
        };

        let mut vars = TemplateVariables::new();
        vars.insert("heading", text("heading"));
        vars.insert("change", text("text"));
        vars.insert("customer_name", customer_name);
        vars.insert("when", when);
        vars.insert("security_url", security_url);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);
        vars.insert("accent_color", &branding.accent_color);

        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// Tell an account's owner about a sign-in unlike their earlier ones: when,
    /// where (`place`, `ip`), from which browser or app (`device`), with a
    /// "This wasn't me" link (`not_me_url`)
    #[allow(clippy::too_many_arguments)]
    pub fn new_sign_in(
        recipient_email: &str,
        customer_name: &str,
        when: &str,
        place: &str,
        ip: &str,
        device: &str,
        not_me_url: &str,
        security_url: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let template = NotificationTemplate::load_localized("new_sign_in_html", locale)?;
        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", customer_name);
        vars.insert("when", when);
        vars.insert("place", place);
        vars.insert("ip", ip);
        vars.insert("device", device);
        vars.insert("not_me_url", not_me_url);
        vars.insert("security_url", security_url);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);
        vars.insert("accent_color", &branding.accent_color);
        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// The one-time `code` that confirms a high-risk sign-in from `place` (`ip`)
    /// with `device`
    #[allow(clippy::too_many_arguments)]
    pub fn sign_in_code(
        recipient_email: &str,
        customer_name: &str,
        code: &str,
        place: &str,
        ip: &str,
        device: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let template = NotificationTemplate::load_localized("sign_in_code_html", locale)?;
        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", customer_name);
        vars.insert("code", code);
        vars.insert("place", place);
        vars.insert("ip", ip);
        vars.insert("device", device);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);
        vars.insert("accent_color", &branding.accent_color);
        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// Tell the store's admins (`recipient_email`) that a sign-in of a staff member
    /// was refused for its risk: when, where, from which browser, and the checks
    /// that fired (`reasons`)
    #[allow(clippy::too_many_arguments)]
    pub fn staff_sign_in_refused(
        recipient_email: &str,
        staff_name: &str,
        staff_email: &str,
        when: &str,
        place: &str,
        ip: &str,
        device: &str,
        reasons: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let template = "staff_sign_in_refused_html";
        Self::staff_alert(
            template,
            recipient_email,
            staff_name,
            staff_email,
            &[when, place, ip, device, reasons],
            branding,
            locale,
        )
    }

    /// Tell the store's admins (`recipient_email`) that a session of a staff member
    /// was ended because its refresh looked too risky: when, where, from which
    /// browser, and the checks that fired (`reasons`)
    #[allow(clippy::too_many_arguments)]
    pub fn staff_session_ended(
        recipient_email: &str,
        staff_name: &str,
        staff_email: &str,
        when: &str,
        place: &str,
        ip: &str,
        device: &str,
        reasons: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let template = "staff_session_ended_html";
        Self::staff_alert(
            template,
            recipient_email,
            staff_name,
            staff_email,
            &[when, place, ip, device, reasons],
            branding,
            locale,
        )
    }

    /// The admins' alert `template` about a staff member; `about`: when, place,
    /// address, browser and the checks that fired
    fn staff_alert(
        template: &str,
        recipient_email: &str,
        staff_name: &str,
        staff_email: &str,
        about: &[&str; 5],
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let [when, place, ip, device, reasons] = *about;
        let template = NotificationTemplate::load_localized(template, locale)?;
        let mut vars = TemplateVariables::new();
        vars.insert("staff_name", staff_name);
        vars.insert("staff_email", staff_email);
        vars.insert("when", when);
        vars.insert("place", place);
        vars.insert("ip", ip);
        vars.insert("device", device);
        vars.insert("reasons", reasons);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);
        vars.insert("accent_color", &branding.accent_color);
        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// Tell staff members that a sign-in to their account with the right password
    /// was refused for its risk (when, where, which browser): if it wasn't them,
    /// someone knows the password and they change it (`security_url`)
    #[allow(clippy::too_many_arguments)]
    pub fn sign_in_blocked(
        recipient_email: &str,
        customer_name: &str,
        when: &str,
        place: &str,
        ip: &str,
        device: &str,
        security_url: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let about = [when, place, ip, device, security_url];
        let template = "sign_in_blocked_html";
        Self::blocked_notice(
            template,
            recipient_email,
            customer_name,
            &about,
            branding,
            locale,
        )
    }

    /// Tell an account's owner that a session of theirs was ended because its
    /// refresh looked too risky (when, where, which browser): if it wasn't them,
    /// they sign out everywhere and change the password (`security_url`)
    #[allow(clippy::too_many_arguments)]
    pub fn session_ended(
        recipient_email: &str,
        customer_name: &str,
        when: &str,
        place: &str,
        ip: &str,
        device: &str,
        security_url: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let about = [when, place, ip, device, security_url];
        let template = "session_ended_html";
        Self::blocked_notice(
            template,
            recipient_email,
            customer_name,
            &about,
            branding,
            locale,
        )
    }

    /// The owner's notice `template`; `about`: when, place, address, browser and
    /// the security page's address
    fn blocked_notice(
        template: &str,
        recipient_email: &str,
        customer_name: &str,
        about: &[&str; 5],
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let [when, place, ip, device, security_url] = *about;
        let template = NotificationTemplate::load_localized(template, locale)?;
        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", customer_name);
        vars.insert("when", when);
        vars.insert("place", place);
        vars.insert("ip", ip);
        vars.insert("device", device);
        vars.insert("security_url", security_url);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);
        vars.insert("accent_color", &branding.accent_color);
        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// Tell a customer that a product they asked about is in stock at a branch
    /// (`location_name`), at least `quantity` of it
    #[allow(clippy::too_many_arguments)]
    pub fn stock_alert(
        recipient_email: &str,
        customer_name: &str,
        product_name: &str,
        location_name: &str,
        quantity: i32,
        product_url: &str,
        branding: &crate::config::BrandingConfig,
        locale: &str,
    ) -> Result<Notification> {
        let template = NotificationTemplate::load_localized("stock_alert_html", locale)?;

        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", customer_name);
        vars.insert("product_name", product_name);
        vars.insert("location_name", location_name);
        vars.insert("quantity", quantity.to_string());
        vars.insert("product_url", product_url);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);
        vars.insert("accent_color", &branding.accent_color);

        Self::create_notification(recipient_email, &template, vars, branding)
    }

    /// Remind a customer of a cart left without an order: its lines at today's
    /// prices, a link to the cart, and the unsubscribe link (in the text and in the
    /// `List-Unsubscribe` header)
    pub fn cart_reminder(
        reminder: &CartReminderMail<'_>,
        branding: &crate::config::BrandingConfig,
    ) -> Result<Notification> {
        let locale = reminder.locale;
        let template = NotificationTemplate::load_localized("cart_reminder_html", locale)?;
        let (rows, text_lines) = Self::cart_reminder_lines(reminder);
        let note = if reminder.vat_included {
            "vat_included"
        } else {
            "vat_excluded"
        };

        let mut vars = TemplateVariables::new();
        vars.insert("customer_name", reminder.customer_name);
        vars.insert("cart_items", &rows);
        vars.insert("lines_text", text_lines.trim_end());
        vars.insert(
            "cart_total",
            i18n::money(locale, reminder.total, reminder.currency),
        );
        vars.insert("price_note", i18n::text(locale, "cart_reminder", note));
        vars.insert("cart_url", reminder.cart_url);
        vars.insert("unsubscribe_url", reminder.unsubscribe_url);
        vars.insert("company_name", &branding.name);
        vars.insert("support_email", &branding.support_email);
        vars.insert("accent_color", &branding.accent_color);

        let mut mail = Self::create_notification(reminder.recipient, &template, vars, branding)?;
        mail.metadata["headers"] = serde_json::json!({
            "List-Unsubscribe": format!("<{}>", reminder.unsubscribe_url),
        });
        Ok(mail)
    }

    /// A reminder's lines as HTML rows (data escaped) and as text, with the count
    /// of the lines not shown
    fn cart_reminder_lines(reminder: &CartReminderMail<'_>) -> (String, String) {
        let locale = reminder.locale;
        let money = |amount: Decimal| i18n::money(locale, amount, reminder.currency);
        let mut rows = String::new();
        let mut text = String::new();
        for line in reminder.lines {
            let name = match &line.variant_title {
                Some(variant) if !variant.is_empty() => format!("{} – {variant}", line.title),
                _ => line.title.clone(),
            };
            rows.push_str(&format!(
                "<tr><td width=\"64\" style=\"padding:8px 8px 8px 0;border-bottom:1px solid #eeeeee;\">{}</td>\
                 <td style=\"padding:8px 0;border-bottom:1px solid #eeeeee;font-size:14px;line-height:1.4;color:#1a1a1a;\">{}\
                 <div style=\"font-size:12px;color:#999999;\">× {}</div></td>\
                 <td align=\"right\" style=\"padding:8px 0;border-bottom:1px solid #eeeeee;font-size:14px;color:#1a1a1a;white-space:nowrap;\">{}</td></tr>",
                Self::line_picture(line.image_url.as_deref()),
                escape_html(&name),
                line.quantity,
                escape_html(&money(line.total))
            ));
            text.push_str(&format!(
                "- {} × {}: {}\n",
                line.quantity,
                name,
                money(line.total)
            ));
        }
        if reminder.more > 0 {
            let more = i18n::text(locale, "cart_reminder", "more")
                .replace("{{ count }}", &reminder.more.to_string());
            rows.push_str(&format!(
                "<tr><td></td><td colspan=\"2\" style=\"padding:8px 0;font-size:13px;color:#777777;\">{}</td></tr>",
                escape_html(&more)
            ));
            text.push_str(&format!("{more}\n"));
        }
        (rows, text)
    }

    /// A line's picture; only absolute web addresses (a relative one shows as a
    /// broken image)
    fn line_picture(url: Option<&str>) -> String {
        url.filter(|u| u.starts_with("https://") || u.starts_with("http://"))
            .map(|u| {
                format!(
                    "<img src=\"{}\" width=\"56\" height=\"56\" alt=\"\" \
                     style=\"display:block;width:56px;height:56px;object-fit:cover;border:1px solid #eeeeee;\">",
                    escape_html(u)
                )
            })
            .unwrap_or_default()
    }

    /// Create notification from template and variables
    fn create_notification(
        recipient_email: &str,
        template: &NotificationTemplate,
        variables: TemplateVariables,
        branding: &crate::config::BrandingConfig,
    ) -> Result<Notification> {
        let subject = template.render_subject(&variables)?;
        let body = template.render(&variables)?;
        let html_body = template.render_html_with_brand(&variables, branding)?;

        Ok(Notification {
            id: Uuid::new_v4(),
            channel: NotificationChannel::Email,
            recipient: recipient_email.to_string(),
            subject,
            body,
            html_body,
            priority: crate::notification::types::NotificationPriority::Normal,
            status: crate::notification::types::DeliveryStatus::Pending,
            attempt_count: 0,
            max_attempts: 3,
            error_message: None,
            metadata: serde_json::json!({"template_id": template.id}),
            scheduled_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            attachments: Vec::new(),
        })
    }

    /// Format order items as HTML table rows (English, prices in US dollars)
    pub fn format_order_items(items: &[OrderItem]) -> String {
        Self::format_order_items_in(items, i18n::BASE_LOCALE, "USD")
    }

    /// Format order items as HTML table rows, labels and prices as written in
    /// `locale` (`price` holds the amount, e.g. "29.99")
    pub fn format_order_items_in(items: &[OrderItem], locale: &str, currency: &str) -> String {
        let mut html = String::new();
        let sku_label = i18n::text(locale, "common", "sku");

        for item in items {
            // Bundle component lines are $0 stock-reservation rows; only the
            // parent bundle line is shown to customers/admins.
            if item.is_bundle_component {
                continue;
            }
            let variant_line = item
                .variant_title
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| {
                    format!(
                        "<span style=\"display:block;font-size:12px;color:#666666;padding-top:2px;\">{}</span>",
                        escape_html(v)
                    )
                })
                .unwrap_or_default();
            let sku_line = if item.sku.is_empty() {
                String::new()
            } else {
                format!(
                    "<span style=\"display:block;font-size:12px;color:#999999;padding-top:2px;\">{sku_label}: {}</span>",
                    escape_html(&item.sku)
                )
            };
            html.push_str(&format!(
                "<tr><td style=\"padding:12px 0;border-bottom:1px solid #f0f0f0;font-size:14px;color:#1a1a1a;\"><span style=\"display:block;font-weight:bold;\">{}</span>{}{}</td><td align=\"center\" width=\"60\" style=\"padding:12px 0;border-bottom:1px solid #f0f0f0;font-size:14px;color:#555555;\">{}</td><td align=\"right\" width=\"100\" style=\"padding:12px 0;border-bottom:1px solid #f0f0f0;font-size:14px;color:#1a1a1a;\">{}</td></tr>",
                escape_html(&item.name),
                variant_line,
                sku_line,
                item.quantity,
                item.price
                    .parse::<Decimal>()
                    .map(|amount| i18n::money(locale, amount, currency))
                    .unwrap_or_else(|_| item.price.clone())
            ));
        }

        html
    }

    /// Format address as HTML. The result is inserted raw (it is in
    /// RAW_HTML_KEYS), so every guest-typed field is escaped here.
    pub fn format_address(address: &Address) -> String {
        format!(
            "<p style=\"margin:0;font-size:13px;line-height:1.7;color:#333333;\"><strong>{}</strong><br>{}<br>{}, {} {}<br>{}</p>",
            escape_html(&address.name),
            escape_html(&address.street),
            escape_html(&address.city),
            escape_html(&address.state),
            escape_html(&address.zip),
            escape_html(&address.country)
        )
    }
}

/// Order item for email templates
#[derive(Debug, Clone)]
pub struct OrderItem {
    pub name: String,
    /// Variant/option selection, e.g. "Degree: 50" (None = no variant line)
    pub variant_title: Option<String>,
    pub sku: String,
    pub quantity: i32,
    pub price: String,
    /// $0 bundle-component fulfillment line; excluded from rendered lists
    #[allow(dead_code)]
    pub is_bundle_component: bool,
}

/// Address for email templates
#[derive(Debug, Clone)]
pub struct Address {
    pub name: String,
    pub street: String,
    pub city: String,
    pub state: String,
    pub zip: String,
    pub country: String,
}

/// Extension trait for NotificationTemplate
#[allow(dead_code)]
trait NotificationTemplateExt {
    fn render_subject(&self, variables: &TemplateVariables) -> Result<String>;
}

impl NotificationTemplateExt for NotificationTemplate {
    fn render_subject(&self, variables: &TemplateVariables) -> Result<String> {
        let mut rendered = self.subject.clone();

        for (key, value) in variables.iter() {
            let placeholder = format!("{{{{ {} }}}}", key);
            rendered = rendered.replace(&placeholder, value);
        }

        Ok(rendered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_order_item_formatting() {
        let items = vec![OrderItem {
            name: "Test Product".to_string(),
            variant_title: None,
            sku: "TEST-001".to_string(),
            quantity: 2,
            price: "29.99".to_string(),
            is_bundle_component: false,
        }];

        let html = EmailNotificationFactory::format_order_items(&items);
        assert!(html.contains("Test Product"));
        assert!(html.contains("TEST-001"));
        assert!(html.contains("2"));
        assert!(html.contains("$29.99"));
        assert!(!html.contains("item-variant"), "plain struct: no marker");
    }

    #[test]
    fn test_order_item_variant_line_renders_under_name() {
        let items = vec![OrderItem {
            name: "Caliber 3 Precision Baseplate".to_string(),
            variant_title: Some("Degree: 50".to_string()),
            sku: "CALIBER3-50".to_string(),
            quantity: 1,
            price: "75.00".to_string(),
            is_bundle_component: false,
        }];

        let html = EmailNotificationFactory::format_order_items(&items);
        assert!(html.contains("Caliber 3 Precision Baseplate"));
        assert!(html.contains("Degree: 50"), "variant line must render");
        // Variant sits inside the same name cell, before the SKU sub-line.
        let name_pos = html.find("Caliber 3 Precision Baseplate").unwrap();
        let variant_pos = html.find("Degree: 50").unwrap();
        let sku_pos = html.find("CALIBER3-50").unwrap();
        assert!(name_pos < variant_pos && variant_pos < sku_pos);
    }

    #[test]
    fn test_order_item_empty_variant_renders_no_line() {
        let items = vec![OrderItem {
            name: "Skate Tool".to_string(),
            variant_title: Some(String::new()),
            sku: "TOOL-01".to_string(),
            quantity: 1,
            price: "25.00".to_string(),
            is_bundle_component: false,
        }];

        let html = EmailNotificationFactory::format_order_items(&items);
        assert!(html.contains("Skate Tool"));
        assert_eq!(
            html.matches("padding-top:2px").count(),
            1,
            "only the SKU line"
        );
    }

    #[test]
    fn customer_text_stays_text_in_html_emails() {
        let evil = "<a href=\"https://evil.test\">Pay here</a>";
        let addr = Address {
            name: evil.to_string(),
            street: "<img src=x onerror=alert(1)>".to_string(),
            city: "Town".to_string(),
            state: String::new(),
            zip: "1000".to_string(),
            country: "BE".to_string(),
        };
        let items = vec![OrderItem {
            name: "<script>steal()</script>".to_string(),
            variant_title: Some("<b>bold</b>".to_string()),
            sku: "<i>".to_string(),
            quantity: 1,
            price: "10.00".to_string(),
            is_bundle_component: false,
        }];
        let notification = EmailNotificationFactory::order_confirmation(OrderConfirmationParams {
            recipient_email: "customer@example.com",
            customer_name: evil,
            order_number: "ORD-1",
            locale: "fr",
            currency: "EUR",
            order_date: chrono::NaiveDate::from_ymd_opt(2026, 11, 12).unwrap(),
            order_total: rust_decimal_macros::dec!(10),
            subtotal: rust_decimal_macros::dec!(10),
            discount_total: rust_decimal_macros::dec!(1),
            discount_code: Some("<u>CODE</u>"),
            shipping_total: rust_decimal_macros::dec!(0),
            shipping_method: "",
            tax_total: rust_decimal_macros::dec!(0),
            items: &items,
            shipping_address: &addr,
            billing_address: &addr,
            branding: &crate::config::BrandingConfig::default(),
        })
        .unwrap();
        let html = notification.html_body.as_deref().unwrap();
        for raw in [
            "<a href=\"https://evil.test\"",
            "<img src=x",
            "<script>",
            "<b>bold",
            "<u>CODE",
            "<i>",
        ] {
            assert!(!html.contains(raw), "{raw} left as markup");
        }
        assert!(html.contains("&lt;script&gt;steal()&lt;/script&gt;"));
        assert!(html.contains("&lt;a href=&quot;https://evil.test&quot;&gt;Pay here"));
        // The plain-text part keeps the text as typed
        assert!(notification.body.contains(evil));
    }

    #[test]
    fn test_order_confirmation_discount_row() {
        let addr = Address {
            name: "John Doe".to_string(),
            street: "123 Main St".to_string(),
            city: "New York".to_string(),
            state: "NY".to_string(),
            zip: "10001".to_string(),
            country: "USA".to_string(),
        };
        let items = vec![OrderItem {
            name: "Caliber 3 Precision Baseplate".to_string(),
            variant_title: Some("Degree: 50".to_string()),
            sku: "CALIBER3-50".to_string(),
            quantity: 1,
            price: "75.00".to_string(),
            is_bundle_component: false,
        }];

        let notification = EmailNotificationFactory::order_confirmation(OrderConfirmationParams {
            recipient_email: "customer@example.com",
            customer_name: "John",
            order_number: "ORD-1",
            locale: "en",
            currency: "USD",
            order_date: chrono::NaiveDate::from_ymd_opt(2026, 10, 17).unwrap(),
            order_total: rust_decimal_macros::dec!(64.75),
            subtotal: rust_decimal_macros::dec!(75.00),
            discount_total: rust_decimal_macros::dec!(12.75),
            discount_code: Some("1V97NIBP40"),
            shipping_total: rust_decimal_macros::dec!(2.50),
            shipping_method: "",
            tax_total: rust_decimal_macros::dec!(0),
            items: &items,
            shipping_address: &addr,
            billing_address: &addr,
            branding: &crate::config::BrandingConfig::default(),
        })
        .expect("order confirmation email must build");

        let html = notification
            .html_body
            .as_deref()
            .expect("html body must be present");
        assert!(
            html.contains("Discount (1V97NIBP40)"),
            "discount row must be labelled with the coupon code"
        );
        assert!(
            html.contains(r#">-$12.75</td>"#),
            "discount amount must be negative"
        );
        assert!(
            html.contains("color:#059669"),
            "discount amount must render green"
        );
        // Plain-text body carries the matching conditional line.
        assert!(notification.body.contains("Discount (1V97NIBP40): -$12.75"));
    }

    #[test]
    fn test_order_confirmation_discount_code_is_escaped() {
        // A coupon code from the database must not inject markup into
        // the HTML body (the discount row is raw HTML in the template).
        let addr = Address {
            name: "John Doe".to_string(),
            street: "123 Main St".to_string(),
            city: "New York".to_string(),
            state: "NY".to_string(),
            zip: "10001".to_string(),
            country: "USA".to_string(),
        };
        let items = vec![];
        let notification = EmailNotificationFactory::order_confirmation(OrderConfirmationParams {
            recipient_email: "customer@example.com",
            customer_name: "John",
            order_number: "ORD-1",
            locale: "en",
            currency: "USD",
            order_date: chrono::NaiveDate::from_ymd_opt(2026, 10, 17).unwrap(),
            order_total: rust_decimal_macros::dec!(62.25),
            subtotal: rust_decimal_macros::dec!(75.00),
            discount_total: rust_decimal_macros::dec!(12.75),
            discount_code: Some("<a href=https://evil.example>click</a>"),
            shipping_total: rust_decimal_macros::dec!(0.00),
            shipping_method: "",
            tax_total: rust_decimal_macros::dec!(0.00),
            items: &items,
            shipping_address: &addr,
            billing_address: &addr,
            branding: &crate::config::BrandingConfig::default(),
        })
        .expect("order confirmation email must build");

        let html = notification
            .html_body
            .as_deref()
            .expect("html body must be present");
        assert!(
            !html.contains("<a href=https://evil.example>"),
            "coupon code must not inject markup into the email HTML"
        );
        assert!(
            html.contains("&lt;a href=https://evil.example&gt;click&lt;/a&gt;"),
            "coupon code must appear escaped in the discount label"
        );
    }

    #[test]
    fn test_order_confirmation_no_discount_no_row() {
        let addr = Address {
            name: "John Doe".to_string(),
            street: "123 Main St".to_string(),
            city: "New York".to_string(),
            state: "NY".to_string(),
            zip: "10001".to_string(),
            country: "USA".to_string(),
        };
        let items = vec![];

        let notification = EmailNotificationFactory::order_confirmation(OrderConfirmationParams {
            recipient_email: "customer@example.com",
            customer_name: "John",
            order_number: "ORD-2",
            locale: "en",
            currency: "USD",
            order_date: chrono::NaiveDate::from_ymd_opt(2026, 10, 17).unwrap(),
            order_total: rust_decimal_macros::dec!(77.50),
            subtotal: rust_decimal_macros::dec!(75.00),
            discount_total: rust_decimal_macros::dec!(0.00),
            discount_code: None,
            shipping_total: rust_decimal_macros::dec!(2.50),
            shipping_method: "",
            tax_total: rust_decimal_macros::dec!(0),
            items: &items,
            shipping_address: &addr,
            billing_address: &addr,
            branding: &crate::config::BrandingConfig::default(),
        })
        .expect("order confirmation email must build");

        let html = notification
            .html_body
            .as_deref()
            .expect("html body must be present");
        assert!(
            !html.contains("Discount"),
            "no discount row must render when there is no discount"
        );
        assert!(!html.contains("{{ discount_row }}"));
        assert!(!notification.body.contains("Discount"));
    }

    #[test]
    fn test_format_order_items_skips_bundle_components() {
        let items = vec![
            OrderItem {
                name: "Race Pack".to_string(),
                variant_title: None,
                sku: "RACE-PACK".to_string(),
                quantity: 1,
                price: "120.00".to_string(),
                is_bundle_component: false,
            },
            // $0 stock-reservation component line: must not render
            OrderItem {
                name: "80mm Maverick Wheels".to_string(),
                variant_title: Some("Degree: 50".to_string()),
                sku: "MAV-80".to_string(),
                quantity: 2,
                price: "0.00".to_string(),
                is_bundle_component: true,
            },
        ];

        let html = EmailNotificationFactory::format_order_items(&items);
        assert!(html.contains("Race Pack"));
        assert!(html.contains("$120.00"));
        assert!(!html.contains("MAV-80"), "component SKU leaked");
        assert!(!html.contains("80mm Maverick"), "component line leaked");
    }

    #[test]
    fn test_address_formatting() {
        let address = Address {
            name: "John Doe".to_string(),
            street: "123 Main St".to_string(),
            city: "New York".to_string(),
            state: "NY".to_string(),
            zip: "10001".to_string(),
            country: "USA".to_string(),
        };

        let html = EmailNotificationFactory::format_address(&address);
        assert!(html.contains("John Doe"));
        assert!(html.contains("123 Main St"));
        assert!(html.contains("New York"));
    }
    /// The stock alert reads in every language with the product, branch, quantity
    /// and link filled in
    #[test]
    fn stock_alerts_read_in_every_language() {
        let branding = crate::config::BrandingConfig::default();
        let url = "https://shop.example/products/ciment-25-kg";
        for locale in ["en", "fr", "nl", "de", "it", "es", "pt", "tr", "ro", "pl"] {
            let mail = EmailNotificationFactory::stock_alert(
                "ann@example.com",
                "Ann",
                "Ciment <25 kg>",
                "North depot",
                12,
                url,
                &branding,
                locale,
            )
            .unwrap();
            let html = mail.html_body.clone().unwrap();
            assert!(mail.subject.contains("Ciment <25 kg>"), "{locale}");
            assert!(html.contains("Ciment &lt;25 kg&gt;") && html.contains("North depot"));
            assert!(html.contains("12") && html.contains(url) && mail.body.contains(url));
            for text in [&html, &mail.body, &mail.subject] {
                assert!(!text.contains("{{"), "{locale}: {text}");
            }
        }
    }

    /// The cart reminder reads in every language: lines (escaped), prices, the cart
    /// link, the unsubscribe link in the text and in the `List-Unsubscribe` header
    #[test]
    fn cart_reminders_read_in_every_language() {
        use crate::services::cart_reminders::ReminderLine;
        let branding = crate::config::BrandingConfig::default();
        let lines = vec![
            ReminderLine {
                id: Uuid::new_v4(),
                title: "Ciment <25 kg>".into(),
                variant_title: None,
                quantity: 3,
                total: Decimal::new(1599, 2),
                image_url: Some("https://cdn.example/c.jpg".into()),
            },
            ReminderLine {
                id: Uuid::new_v4(),
                title: "Sable".into(),
                variant_title: Some("0/2".into()),
                quantity: 1,
                total: Decimal::new(500, 2),
                image_url: Some("/uploads/relative.jpg".into()),
            },
        ];
        let unsubscribe = "https://shop.example/account/unsubscribe?token=abc.def";
        for locale in ["en", "fr", "nl", "de", "it", "es", "pt", "tr", "ro", "pl"] {
            let reminder = CartReminderMail {
                recipient: "ann@example.com",
                customer_name: "Ann",
                locale,
                currency: "EUR",
                lines: &lines,
                more: 2,
                total: Decimal::new(2099, 2),
                vat_included: true,
                cart_url: "https://shop.example/cart?lang=fr",
                unsubscribe_url: unsubscribe,
            };
            let mail = EmailNotificationFactory::cart_reminder(&reminder, &branding).unwrap();
            let html = mail.html_body.clone().unwrap();
            assert!(html.contains("Ciment &lt;25 kg&gt;") && html.contains("Sable – 0/2"));
            assert!(html.contains("https://cdn.example/c.jpg"), "{locale}");
            assert!(
                !html.contains("/uploads/relative.jpg"),
                "relative images left out"
            );
            assert!(html.contains("cart?lang=fr") && html.contains(unsubscribe));
            assert!(mail.body.contains(unsubscribe) && mail.body.contains("Ciment <25 kg>"));
            assert!(html.contains('2'), "{locale}: lines not shown are counted");
            assert_eq!(
                mail.metadata["headers"]["List-Unsubscribe"],
                format!("<{unsubscribe}>")
            );
            // The push notification's texts, with their placeholders
            let push_body = i18n::text(locale, "cart_reminder", "push_body");
            assert_ne!(
                i18n::text(locale, "cart_reminder", "push_title"),
                "push_title"
            );
            assert!(push_body.contains("{{ count }}") && push_body.contains("{{ total }}"));
            for text in [&html, &mail.body, &mail.subject] {
                assert!(!text.contains("{{"), "{locale}: {text}");
            }
        }
    }

    /// Each change the owner is told about reads in every language, with its own
    /// subject and text, and nothing left untranslated or unfilled
    #[test]
    fn security_notices_name_the_change_in_every_language() {
        use crate::services::two_factor::events::NOTIFIED;
        let branding = crate::config::BrandingConfig::default();
        let url = "https://shop.example/account/security";
        for locale in ["en", "fr", "nl", "de", "it", "es", "pt", "tr", "ro", "pl"] {
            let mut subjects = std::collections::HashSet::new();
            for change in NOTIFIED {
                let mail = EmailNotificationFactory::security_notice(
                    "ann@example.com",
                    "Ann <b>Lee</b>",
                    change,
                    "17 Nov 2026 10:00 UTC",
                    url,
                    &branding,
                    locale,
                )
                .unwrap();
                let html = mail.html_body.clone().unwrap();
                let heading = i18n::text(locale, "security_notice", &format!("{change}_heading"));
                assert_eq!(mail.subject, heading, "{locale} {change}");
                assert!(
                    subjects.insert(mail.subject.clone()),
                    "{locale}: same subject"
                );
                assert!(
                    html.contains(url) && mail.body.contains(url),
                    "{locale} {change}"
                );
                assert!(
                    html.contains("Ann &lt;b&gt;Lee"),
                    "{locale}: name not escaped"
                );
                for text in [&html, &mail.body, &mail.subject] {
                    assert!(!text.contains("{{"), "{locale} {change}: {text}");
                    assert!(!text.contains("_heading") && !text.contains("_text"));
                }
            }
        }
        let other = EmailNotificationFactory::security_notice(
            "ann@example.com",
            "Ann",
            "sign_in",
            "now",
            url,
            &branding,
            "en",
        );
        assert!(other.is_err(), "only the listed changes send a notice");
    }

    fn hostile_address() -> Address {
        Address {
            name: "<script>alert(1)</script>Eve".to_string(),
            street: "<img src=x onerror=alert(2)>1 Rd".to_string(),
            city: "A&B\"town".to_string(),
            state: "<b>".to_string(),
            zip: "'0'".to_string(),
            country: "<i>US</i>".to_string(),
        }
    }

    #[test]
    fn test_address_formatting_escapes_guest_fields() {
        let html = EmailNotificationFactory::format_address(&hostile_address());
        // Structure stays markup
        assert!(html.starts_with("<p style="));
        assert!(html.contains("<strong>&lt;script&gt;alert(1)&lt;/script&gt;Eve</strong><br>"));
        // Every guest-typed field is escaped
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img"));
        assert!(!html.contains("<b>") && !html.contains("<i>"));
        assert!(html.contains("A&amp;B&quot;town"));
        assert!(html.contains("&#39;0&#39;"));
    }

    fn confirmation_html(addr: &Address) -> String {
        let items = vec![];
        let notification = EmailNotificationFactory::order_confirmation(OrderConfirmationParams {
            recipient_email: "customer@example.com",
            customer_name: "John",
            order_number: "ORD-3",
            locale: "en",
            currency: "USD",
            order_date: chrono::NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(),
            order_total: rust_decimal_macros::dec!(108.00),
            subtotal: rust_decimal_macros::dec!(88.00),
            discount_total: rust_decimal_macros::dec!(0.00),
            discount_code: None,
            shipping_total: rust_decimal_macros::dec!(20.00),
            shipping_method: "",
            tax_total: rust_decimal_macros::dec!(0.00),
            items: &items,
            shipping_address: addr,
            billing_address: addr,
            branding: &crate::config::BrandingConfig::default(),
        })
        .expect("order confirmation email must build");
        notification.html_body.expect("html body must be present")
    }

    #[test]
    fn test_order_confirmation_address_renders_as_markup() {
        let addr = Address {
            name: "John Doe".to_string(),
            street: "123 Main St, Apt 5".to_string(),
            city: "Brookline".to_string(),
            state: "MA".to_string(),
            zip: "02446".to_string(),
            country: "US".to_string(),
        };
        let html = confirmation_html(&addr);
        assert!(
            html.contains(
                "<strong>John Doe</strong><br>123 Main St, Apt 5<br>Brookline, MA 02446<br>US</p>"
            ),
            "address block must render as markup: {html}"
        );
        assert!(
            !html.contains("&lt;strong&gt;"),
            "address markup double-escaped"
        );
        assert!(
            !html.contains("&lt;br&gt;"),
            "address markup double-escaped"
        );
    }

    #[test]
    fn test_order_confirmation_address_escapes_hostile_fields() {
        let html = confirmation_html(&hostile_address());
        assert!(!html.contains("<script>alert(1)"));
        assert!(!html.contains("<img src=x"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;Eve"));
    }
}
