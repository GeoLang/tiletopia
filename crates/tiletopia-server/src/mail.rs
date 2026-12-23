use lettre::message::Mailbox;
use lettre::message::header::ContentType;
use lettre::transport::smtp::AsyncSmtpTransport;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Address, AsyncTransport, Message, Tokio1Executor};
use std::time::Duration;

use crate::sign_in::set_value;

pub const SMTP_HOST_ENV: &str = "TILETOPIA_SMTP_HOST";
pub const SMTP_PORT_ENV: &str = "TILETOPIA_SMTP_PORT";
pub const SMTP_ENCRYPTION_ENV: &str = "TILETOPIA_SMTP_ENCRYPTION";
pub const SMTP_USERNAME_ENV: &str = "TILETOPIA_SMTP_USERNAME";
pub const SMTP_PASSWORD_ENV: &str = "TILETOPIA_SMTP_PASSWORD";
pub const SMTP_FROM_ENV: &str = "TILETOPIA_SMTP_FROM";

const SMTP_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Mailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

impl Mailer {
    pub fn resolve(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let Some(host) = set_value(&lookup, SMTP_HOST_ENV) else {
            return Ok(None);
        };
        let from = set_value(&lookup, SMTP_FROM_ENV)
            .ok_or_else(|| format!("{SMTP_HOST_ENV} is set and {SMTP_FROM_ENV} is not"))?
            .parse::<Mailbox>()
            .map_err(|error| format!("{SMTP_FROM_ENV} is not an email address: {error}"))?;
        let encryption = set_value(&lookup, SMTP_ENCRYPTION_ENV);
        let builder = match encryption.as_deref() {
            None | Some("starttls") => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&host),
            Some("tls") => AsyncSmtpTransport::<Tokio1Executor>::relay(&host),
            Some("none") => Ok(AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(
                &host,
            )),
            Some(other) => {
                return Err(format!(
                    "{SMTP_ENCRYPTION_ENV} is {other:?}, expected starttls, tls or none"
                ));
            }
        };
        let mut builder = builder
            .map_err(|error| format!("{SMTP_HOST_ENV} is {host:?}: {error}"))?
            .timeout(Some(SMTP_TIMEOUT));
        if let Some(port) = set_value(&lookup, SMTP_PORT_ENV) {
            builder = builder.port(
                port.parse()
                    .map_err(|_| format!("{SMTP_PORT_ENV} is {port:?}, not a port number"))?,
            );
        }
        builder = match (
            set_value(&lookup, SMTP_USERNAME_ENV),
            set_value(&lookup, SMTP_PASSWORD_ENV),
        ) {
            (Some(username), Some(password)) => {
                builder.credentials(Credentials::new(username, password))
            }
            (None, None) => builder,
            _ => {
                return Err(format!(
                    "{SMTP_USERNAME_ENV} and {SMTP_PASSWORD_ENV} have to be set together"
                ));
            }
        };
        Ok(Some(Self {
            transport: builder.build(),
            from,
        }))
    }

    pub(crate) async fn send(&self, to: &str, subject: &str, text: String) -> Result<(), String> {
        let to: Address = to
            .parse()
            .map_err(|error| format!("the account's email is not an address: {error}"))?;
        let message = Message::builder()
            .from(self.from.clone())
            .to(Mailbox::new(None, to))
            .subject(subject)
            .header(ContentType::TEXT_PLAIN)
            .body(text)
            .map_err(|error| error.to_string())?;
        self.transport
            .send(message)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}
