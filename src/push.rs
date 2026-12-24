use std::io::ErrorKind;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use aws_lc_rs::aead::{AES_128_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::agreement::{ECDH_P256, PrivateKey, UnparsedPublicKey, agree};
use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::error::Unspecified;
use aws_lc_rs::hkdf::{HKDF_SHA256, KeyType, Salt};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::{Value, json};
use ureq::Timeout;

use crate::phones::{HiddenPushPermit, Phone, SigningKeys};

const CONTACT_FOR_APPLE: &str = env!("CARGO_PKG_REPOSITORY");
const KEEP_ALERT_FOR_AN_OFFLINE_PHONE: Duration = Duration::from_secs(4 * 3600);
const NEVER_REPLACE_AN_ALERT_APPLE_KEEPS: Duration = Duration::ZERO;
const SIGNED_TOKEN_LIFETIME: SignedDuration = SignedDuration::from_hours(12);
const SIGNED_TOKEN_REUSE: SignedDuration = SignedDuration::from_hours(11);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const RETRY_AFTER_NETWORK_ERROR: SignedDuration = SignedDuration::from_secs(15);
const RETRY_AFTER_SERVER_ERROR: SignedDuration = SignedDuration::from_secs(30);

const DECLARATIVE_WEB_PUSH: u32 = 8030;
const HIDDEN_PUSH: &str = "hidden";
const TOPIC_BYTES_THAT_FILL_ITS_32_CHARS: usize = 24;
const TITLE_MAX_CHARS: usize = 100;
const BODY_MAX_CHARS: usize = 300;
const TAGS_MAX: usize = 100;

const SALT_LEN: usize = 16;
const RECORD_SIZE: u32 = 4096;
const LAST_RECORD_DELIMITER: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadList {
    pub ids: Vec<u64>,
    pub last_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NewestTags(Vec<String>);

impl NewestTags {
    pub fn of(ids: &[u64]) -> Self {
        let newest = &ids[ids.len().saturating_sub(TAGS_MAX)..];
        Self(newest.iter().map(u64::to_string).collect())
    }

    pub fn joined(&self, separator: &str) -> String {
        self.0.join(separator)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Push {
    pub title: String,
    pub body: String,
    pub tag: String,
    pub replaces_undelivered: String,
    pub thread_link: Option<String>,
    pub unread: Option<UnreadList>,
}

impl Push {
    fn payload(&self, app_url: &str, silent: bool) -> String {
        let mut notification = json!({
            "title": shorten(&self.title, TITLE_MAX_CHARS),
            "body": shorten(&self.body, BODY_MAX_CHARS),
            "navigate": self.thread_link.as_deref().unwrap_or(app_url),
            "tag": self.tag,
            "silent": silent,
        });
        let mut message = json!({ "web_push": DECLARATIVE_WEB_PUSH });
        if let Some(unread) = &self.unread {
            let tags = NewestTags::of(&unread.ids);
            notification["data"] = json!({ "unread": tags, "lastId": unread.last_id });
            for place_some_ios_version_reads in [&mut message, &mut notification] {
                place_some_ios_version_reads["mutable"] = json!(true);
                place_some_ios_version_reads["app_badge"] = json!(unread.ids.len());
            }
        }
        message["notification"] = notification;
        message.to_string()
    }
}

pub struct HiddenPush {
    pub tags_to_close: NewestTags,
    pub unread_count: usize,
}

impl HiddenPush {
    fn payload(&self) -> String {
        json!({ "close": self.tags_to_close, "unreadCount": self.unread_count }).to_string()
    }
}

fn topic(replaces_undelivered: &str) -> String {
    let hash = digest(&SHA256, replaces_undelivered.as_bytes());
    URL_SAFE_NO_PAD.encode(&hash.as_ref()[..TOPIC_BYTES_THAT_FILL_ITS_32_CHARS])
}

fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max_chars - 1).collect();
    format!("{}…", kept.trim_end())
}

pub enum PushError {
    RetryLater {
        after: SignedDuration,
        reason: String,
        may_have_arrived: bool,
    },
    PhoneGone,
    Refused(String),
}

pub struct NotSent {
    pub permit: HiddenPushPermit,
    pub error: PushError,
}

fn error_for_answer(code: u16, answer: &str) -> PushError {
    let reason = serde_json::from_str::<Value>(answer)
        .ok()
        .and_then(|answer| answer.get("reason")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| "no reason given".to_owned());
    let reason = format!("Apple answered {code}: {reason}");
    match code {
        404 | 410 => PushError::PhoneGone,
        429 | 500.. => PushError::RetryLater {
            after: RETRY_AFTER_SERVER_ERROR,
            reason,
            may_have_arrived: false,
        },
        _ => PushError::Refused(reason),
    }
}

fn request_may_have_arrived(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::Timeout(stage) => !matches!(stage, Timeout::Resolve | Timeout::Connect),
        ureq::Error::Io(error) => matches!(
            error.kind(),
            ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
                | ErrorKind::TimedOut
        ),
        ureq::Error::Protocol(_) => true,
        _ => false,
    }
}

struct SignedToken {
    push_service: String,
    token: String,
    signed_at: Timestamp,
}

impl SignedToken {
    fn is_reusable(&self, push_service: &str, now: Timestamp) -> bool {
        let reuse = self.signed_at..self.signed_at + SIGNED_TOKEN_REUSE;
        self.push_service == push_service && reuse.contains(&now)
    }
}

pub struct ApplePush {
    agent: ureq::Agent,
    key_pair: EcdsaKeyPair,
    public_key: String,
    signed_token: Mutex<Option<SignedToken>>,
}

impl ApplePush {
    pub fn new(keys: &SigningKeys) -> Result<Self> {
        let decode = |key: &str| URL_SAFE_NO_PAD.decode(key);
        let key_pair = EcdsaKeyPair::from_private_key_and_public_key(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            &decode(&keys.private_key).context("the saved private key is damaged")?,
            &decode(&keys.public_key).context("the saved public key is damaged")?,
        )
        .map_err(|_| anyhow!("the saved keys do not belong together"))?;
        Ok(Self {
            agent: ureq::Agent::config_builder()
                .timeout_resolve(Some(CONNECT_TIMEOUT))
                .timeout_connect(Some(CONNECT_TIMEOUT))
                .timeout_global(Some(REQUEST_TIMEOUT))
                .http_status_as_error(false)
                .build()
                .into(),
            key_pair,
            public_key: keys.public_key.clone(),
            signed_token: Mutex::new(None),
        })
    }

    pub fn send(
        &self,
        phone: &Phone,
        push: &Push,
        silent: bool,
        now: Timestamp,
    ) -> Result<(), PushError> {
        let payload = push.payload(phone.app_url().as_str(), silent);
        let keep = KEEP_ALERT_FOR_AN_OFFLINE_PHONE;
        self.post(phone, &payload, &push.replaces_undelivered, keep, now)
    }

    pub fn send_hidden(
        &self,
        permit: HiddenPushPermit,
        push: &HiddenPush,
        now: Timestamp,
    ) -> Result<(), Box<NotSent>> {
        let keep = NEVER_REPLACE_AN_ALERT_APPLE_KEEPS;
        match self.post(permit.phone(), &push.payload(), HIDDEN_PUSH, keep, now) {
            Ok(())
            | Err(PushError::RetryLater {
                may_have_arrived: true,
                ..
            }) => Ok(()),
            Err(error) => Err(Box::new(NotSent { permit, error })),
        }
    }

    fn post(
        &self,
        phone: &Phone,
        payload: &str,
        replaces_undelivered: &str,
        keep_for_an_offline_phone: Duration,
        now: Timestamp,
    ) -> Result<(), PushError> {
        let refused = |error: anyhow::Error| PushError::Refused(format!("{error:#}"));
        let body = encrypt_for(phone, payload.as_bytes()).map_err(refused)?;
        let authorization = self
            .authorization(phone.endpoint().origin(), now)
            .map_err(refused)?;
        let mut response = self
            .agent
            .post(phone.endpoint().as_str())
            .header("Authorization", authorization)
            .header("Content-Encoding", "aes128gcm")
            .header("Content-Type", "application/octet-stream")
            .header("TTL", keep_for_an_offline_phone.as_secs().to_string())
            .header("Urgency", "high")
            .header("Topic", topic(replaces_undelivered))
            .send(&body[..])
            .map_err(|error| PushError::RetryLater {
                after: RETRY_AFTER_NETWORK_ERROR,
                reason: format!("cannot reach Apple: {error}"),
                may_have_arrived: request_may_have_arrived(&error),
            })?;
        if response.status().is_success() {
            return Ok(());
        }
        let answer = response.body_mut().read_to_string().unwrap_or_default();
        Err(error_for_answer(response.status().as_u16(), &answer))
    }

    fn authorization(&self, push_service: &str, now: Timestamp) -> Result<String> {
        let mut signed_token = self
            .signed_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let token = match signed_token.take() {
            Some(signed) if signed.is_reusable(push_service, now) => signed,
            _ => SignedToken {
                push_service: push_service.to_owned(),
                token: self.sign_token(push_service, now + SIGNED_TOKEN_LIFETIME)?,
                signed_at: now,
            },
        };
        let token = &signed_token.insert(token).token;
        Ok(format!("vapid t={token}, k={}", self.public_key))
    }

    fn sign_token(&self, push_service: &str, expires_at: Timestamp) -> Result<String> {
        let header = json!({ "typ": "JWT", "alg": "ES256" });
        let claims = json!({
            "aud": push_service,
            "exp": expires_at.as_second(),
            "sub": CONTACT_FOR_APPLE,
        });
        let [header, claims] =
            [header, claims].map(|part| URL_SAFE_NO_PAD.encode(part.to_string()));
        let signed_part = format!("{header}.{claims}");
        let signature = self
            .key_pair
            .sign(&SystemRandom::new(), signed_part.as_bytes())
            .map_err(|_| anyhow!("cannot sign the request"))?;
        Ok(format!(
            "{signed_part}.{}",
            URL_SAFE_NO_PAD.encode(signature)
        ))
    }
}

fn encrypt_for(phone: &Phone, message: &[u8]) -> Result<Vec<u8>> {
    let mut salt = [0; SALT_LEN];
    aws_lc_rs::rand::fill(&mut salt)
        .and_then(|()| PrivateKey::generate(&ECDH_P256))
        .and_then(|one_time_key| {
            encrypt(
                message,
                phone.public_key(),
                phone.secret(),
                &one_time_key,
                salt,
            )
        })
        .map_err(|_| anyhow!("cannot encrypt the alert for this phone"))
}

struct OutputLength(usize);

impl KeyType for OutputLength {
    fn len(&self) -> usize {
        self.0
    }
}

fn derive<const LENGTH: usize>(
    salt: &[u8],
    secret: &[u8],
    purpose: &[&[u8]],
) -> Result<[u8; LENGTH], Unspecified> {
    let mut derived = [0; LENGTH];
    Salt::new(HKDF_SHA256, salt)
        .extract(secret)
        .expand(purpose, OutputLength(LENGTH))?
        .fill(&mut derived)?;
    Ok(derived)
}

fn encrypt(
    message: &[u8],
    phone_public_key: &[u8],
    phone_secret: &[u8],
    one_time_key: &PrivateKey,
    salt: [u8; SALT_LEN],
) -> Result<Vec<u8>, Unspecified> {
    let one_time_public_key = one_time_key.compute_public_key()?;
    let one_time_public_key = one_time_public_key.as_ref();
    let message_secret: [u8; 32] = agree(
        one_time_key,
        UnparsedPublicKey::new(&ECDH_P256, phone_public_key),
        Unspecified,
        |shared_secret| {
            derive(
                phone_secret,
                shared_secret,
                &[b"WebPush: info\0", phone_public_key, one_time_public_key],
            )
        },
    )?;
    let key: [u8; 16] = derive(&salt, &message_secret, &[b"Content-Encoding: aes128gcm\0"])?;
    let nonce: [u8; NONCE_LEN] = derive(&salt, &message_secret, &[b"Content-Encoding: nonce\0"])?;

    let mut sealed = message.to_vec();
    sealed.push(LAST_RECORD_DELIMITER);
    LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key)?).seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::empty(),
        &mut sealed,
    )?;

    let mut body = salt.to_vec();
    body.extend(RECORD_SIZE.to_be_bytes());
    body.push(one_time_public_key.len() as u8);
    body.extend(one_time_public_key);
    body.extend(sealed);
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phones::tests::phone;

    const APPLE_MAX_BODY_BYTES: usize = 4096;

    #[test]
    fn encryption_matches_the_example_in_the_standard() {
        let decoded = |text| URL_SAFE_NO_PAD.decode(text).unwrap();
        let one_time_key = PrivateKey::from_private_key(
            &ECDH_P256,
            &decoded("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw"),
        )
        .unwrap();
        let body = encrypt(
            b"When I grow up, I want to be a watermelon",
            phone().public_key(),
            phone().secret(),
            &one_time_key,
            decoded("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap(),
        )
        .unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.encode(body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn largest_alert_fits_what_apple_accepts() {
        let largest = Push {
            title: "🦀".repeat(5000),
            body: "🦀".repeat(5000),
            tag: u64::MAX.to_string(),
            replaces_undelivered: "thread".into(),
            thread_link: Some(format!("https://app.t3.codes/threads/{}", "%3A".repeat(40))),
            unread: Some(UnreadList {
                ids: (1_000_000..1_005_000).collect(),
                last_id: u64::MAX,
            }),
        };
        let payload = largest.payload(phone().app_url().as_str(), false);
        let body = encrypt_for(&phone(), payload.as_bytes()).unwrap();
        assert!(body.len() <= APPLE_MAX_BODY_BYTES, "{}", body.len());
    }

    #[test]
    fn only_a_request_that_never_left_is_known_not_to_have_arrived() {
        let failed_with = |kind: ErrorKind| ureq::Error::Io(kind.into());
        for never_left in [
            ureq::Error::HostNotFound,
            ureq::Error::Timeout(Timeout::Connect),
            failed_with(ErrorKind::ConnectionRefused),
            failed_with(ErrorKind::NetworkUnreachable),
        ] {
            assert!(!request_may_have_arrived(&never_left), "{never_left}");
        }
        for left in [
            ureq::Error::Timeout(Timeout::Global),
            ureq::Error::Timeout(Timeout::RecvResponse),
            failed_with(ErrorKind::ConnectionReset),
        ] {
            assert!(request_may_have_arrived(&left), "{left}");
        }
    }

    #[test]
    fn signed_token_is_reused_because_apple_forbids_a_new_one_more_than_once_an_hour() {
        let apple = ApplePush::new(&SigningKeys::generate().unwrap()).unwrap();
        let after = |hours| {
            let now = Timestamp::UNIX_EPOCH + SignedDuration::from_hours(hours);
            apple
                .authorization("https://web.push.apple.com", now)
                .unwrap()
        };
        let first = after(0);
        assert_eq!(after(10), first);
        assert_ne!(after(11), first);
    }
}
