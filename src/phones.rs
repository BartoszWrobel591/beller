use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Error, Result, anyhow, bail};
use aws_lc_rs::encoding::{AsBigEndian, EcPrivateKeyBin};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::address::HttpsAddress;
use crate::saved::Saved;

type PublicKey = [u8; 65];

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UncheckedPhone {
    endpoint: String,
    p256dh: String,
    auth: String,
    app_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "UncheckedPhone", into = "UncheckedPhone")]
pub struct Phone {
    endpoint: HttpsAddress,
    public_key: PublicKey,
    secret: [u8; 16],
    app_url: HttpsAddress,
}

impl TryFrom<UncheckedPhone> for Phone {
    type Error = Error;

    fn try_from(unchecked: UncheckedPhone) -> Result<Self> {
        let Some(endpoint) = HttpsAddress::parse(&unchecked.endpoint)
            .filter(|address| address.host().ends_with(".push.apple.com"))
        else {
            bail!("Only iPhone and iPad can get these alerts.");
        };
        let Some(app_url) = HttpsAddress::parse(&unchecked.app_url) else {
            bail!("The address of this app is missing.");
        };
        let (Some(public_key), Some(secret)) = (key(&unchecked.p256dh), key(&unchecked.auth))
        else {
            bail!("The encryption keys of this phone are missing.");
        };
        Ok(Self {
            endpoint,
            public_key,
            secret,
            app_url,
        })
    }
}

impl From<Phone> for UncheckedPhone {
    fn from(phone: Phone) -> Self {
        Self {
            endpoint: phone.endpoint.as_str().to_owned(),
            p256dh: URL_SAFE_NO_PAD.encode(phone.public_key),
            auth: URL_SAFE_NO_PAD.encode(phone.secret),
            app_url: phone.app_url.as_str().to_owned(),
        }
    }
}

fn key<const LENGTH: usize>(base64: &str) -> Option<[u8; LENGTH]> {
    URL_SAFE_NO_PAD.decode(base64).ok()?.try_into().ok()
}

impl Phone {
    pub fn endpoint(&self) -> &HttpsAddress {
        &self.endpoint
    }

    pub fn public_key(&self) -> &PublicKey {
        &self.public_key
    }

    pub fn secret(&self) -> &[u8; 16] {
        &self.secret
    }

    pub fn app_url(&self) -> &HttpsAddress {
        &self.app_url
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SigningKeys {
    pub public_key: String,
    pub private_key: String,
}

impl SigningKeys {
    pub fn generate() -> Result<Self> {
        let failed = |_| anyhow!("cannot create the signing keys");
        let pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).map_err(failed)?;
        let private_key: EcPrivateKeyBin = pair.private_key().as_be_bytes().map_err(failed)?;
        Ok(Self {
            public_key: URL_SAFE_NO_PAD.encode(pair.public_key()),
            private_key: URL_SAFE_NO_PAD.encode(private_key.as_ref()),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeysAndPhones {
    keys: SigningKeys,
    phones: Vec<Phone>,
    #[serde(default)]
    ready_for_hidden_push: BTreeSet<String>,
    #[serde(skip)]
    replaced_keys: HashMap<String, PublicKey>,
}

impl KeysAndPhones {
    fn without_phones(keys: SigningKeys) -> Self {
        Self {
            keys,
            phones: Vec::new(),
            ready_for_hidden_push: BTreeSet::new(),
            replaced_keys: HashMap::new(),
        }
    }

    fn with_endpoint(&self, endpoint: &str) -> Option<&Phone> {
        let has_endpoint = |phone: &&Phone| phone.endpoint.as_str() == endpoint;
        self.phones.iter().find(has_endpoint)
    }

    fn add(&mut self, phone: Phone) -> bool {
        if self
            .replaced_keys
            .values()
            .any(|key| *key == phone.public_key)
        {
            return false;
        }
        let has_its_key = |known: &Phone| known.public_key == phone.public_key;
        let is_new = !self.phones.iter().any(has_its_key);
        if is_new {
            let endpoint = phone.endpoint.as_str().to_owned();
            self.ready_for_hidden_push.insert(endpoint);
        }
        self.phones.retain(|known| known.endpoint != phone.endpoint);
        self.phones.push(phone);
        is_new
    }

    fn renew(&mut self, replaced_endpoint: &str, renewed: Phone) {
        let endpoint = renewed.endpoint.as_str().to_owned();
        let replaced = self.with_endpoint(replaced_endpoint);
        let replaced_key = replaced.map(|phone| phone.public_key);
        self.add(renewed);
        if endpoint != replaced_endpoint {
            self.forget(replaced_endpoint);
            self.replaced_keys
                .extend(replaced_key.map(|key| (endpoint, key)));
        }
    }

    fn forget(&mut self, endpoint: &str) {
        self.phones
            .retain(|known| known.endpoint.as_str() != endpoint);
        self.ready_for_hidden_push.remove(endpoint);
        self.replaced_keys.remove(endpoint);
    }
}

pub struct Phones {
    keys: SigningKeys,
    saved: Mutex<Saved<KeysAndPhones>>,
}

impl Phones {
    pub fn load_or_create(file: PathBuf) -> Result<Self> {
        if let Some(phones) = Self::load(file.clone())? {
            return Ok(phones);
        }
        let no_phones_yet = KeysAndPhones::without_phones(SigningKeys::generate()?);
        let mut created = Saved::not_yet_on_disk(no_phones_yet, file);
        created.write_if_different()?;
        Ok(Self::from(created))
    }

    pub fn load(file: PathBuf) -> Result<Option<Self>> {
        Ok(Saved::load(file)?.map(Self::from))
    }

    pub fn keys(&self) -> &SigningKeys {
        &self.keys
    }

    pub fn all(&self) -> Vec<Phone> {
        self.locked().phones.clone()
    }

    pub fn with_endpoint(&self, endpoint: &str) -> Option<Phone> {
        self.locked().with_endpoint(endpoint).cloned()
    }

    pub fn add(&self, phone: Phone) -> Result<bool> {
        self.locked().change(|saved| saved.add(phone))
    }

    pub fn renew(&self, replaced_endpoint: &str, renewed: Phone) -> Result<()> {
        self.locked()
            .change(|saved| saved.renew(replaced_endpoint, renewed))
    }

    pub fn remove(&self, endpoint: &str) -> Result<()> {
        self.locked().change(|saved| saved.forget(endpoint))
    }

    pub fn ready_for_hidden_push(&self) -> Vec<String> {
        let saved = self.locked();
        saved.ready_for_hidden_push.iter().cloned().collect()
    }

    pub fn must_renew(&self, endpoint: &str) -> bool {
        let saved = self.locked();
        saved.with_endpoint(endpoint).is_some() && !saved.ready_for_hidden_push.contains(endpoint)
    }

    pub fn use_up_readiness(&self, endpoint: &str) -> Result<bool> {
        self.locked()
            .change(|saved| saved.ready_for_hidden_push.remove(endpoint))
    }

    pub fn give_back_readiness(&self, endpoint: &str) -> Result<()> {
        self.locked().change(|saved| {
            saved.ready_for_hidden_push.insert(endpoint.to_owned());
        })
    }

    fn locked(&self) -> MutexGuard<'_, Saved<KeysAndPhones>> {
        self.saved.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl From<Saved<KeysAndPhones>> for Phones {
    fn from(saved: Saved<KeysAndPhones>) -> Self {
        Self {
            keys: saved.keys.clone(),
            saved: Mutex::new(saved),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use serde_json::{Value, json};

    use super::*;

    const APP: &str = "https://pc.example.ts.net:8443/";
    const PUBLIC_KEY: &str =
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    const RENEWED_PUBLIC_KEY: &str =
        "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
    const SECRET: &str = "BTBZMqHH6r4Tts7J_aSIgg";

    fn phone_with(endpoint: &str) -> Value {
        json!({ "endpoint": endpoint, "p256dh": PUBLIC_KEY, "auth": SECRET, "appUrl": APP })
    }

    pub fn phone() -> Phone {
        serde_json::from_value(phone_with("https://web.push.apple.com/a")).unwrap()
    }

    pub fn no_phones() -> Phones {
        let keys = SigningKeys::generate().unwrap();
        Phones::from(Saved::only_in_memory(KeysAndPhones::without_phones(keys)))
    }

    pub fn phones_with_one() -> Phones {
        let phones = no_phones();
        phones.add(phone()).unwrap();
        phones
    }

    pub fn renewed_phone() -> Phone {
        let mut renewed = phone_with("https://web.push.apple.com/renewed");
        renewed["p256dh"] = json!(RENEWED_PUBLIC_KEY);
        serde_json::from_value(renewed).unwrap()
    }

    #[test]
    fn phone_takes_one_hidden_push_for_each_subscription() {
        let phones = phones_with_one();
        let endpoint = phone().endpoint.as_str().to_owned();
        assert!(phones.use_up_readiness(&endpoint).unwrap());
        assert!(!phones.use_up_readiness(&endpoint).unwrap());

        assert!(!phones.add(phone()).unwrap());
        phones.renew(&endpoint, phone()).unwrap();
        assert!(phones.must_renew(&endpoint));

        let new_subscription_at_the_same_address = Phone {
            endpoint: phone().endpoint,
            ..renewed_phone()
        };
        phones
            .renew(&endpoint, new_subscription_at_the_same_address)
            .unwrap();
        assert!(!phones.must_renew(&endpoint));
        assert_eq!(phones.ready_for_hidden_push(), [endpoint]);
    }

    #[test]
    fn subscription_that_was_replaced_is_not_added_again() {
        let phones = phones_with_one();
        let old = phone().endpoint.as_str().to_owned();
        phones.renew(&old, renewed_phone()).unwrap();
        assert!(!phones.add(phone()).unwrap());
        assert!(!phones.must_renew(&old));
        assert_eq!(phones.all(), [renewed_phone()]);
    }

    #[test]
    fn alerts_can_only_be_addressed_to_apple() {
        for elsewhere in [
            "https://example.com/a",
            "http://web.push.apple.com/a",
            "https://web.push.apple.com@example.com/a",
            "https://example.com/.push.apple.com",
            "https://evilpush.apple.com.example.com/a",
        ] {
            assert!(
                serde_json::from_value::<Phone>(phone_with(elsewhere)).is_err(),
                "{elsewhere}"
            );
        }
    }

    #[test]
    fn phones_file_keeps_its_format() {
        let mut file = json!({
            "keys": { "publicKey": "public", "privateKey": "private" },
            "phones": [phone_with("https://web.push.apple.com/a")],
        });
        let loaded: KeysAndPhones = serde_json::from_value(file.clone()).unwrap();
        assert_eq!(loaded.phones, [phone()]);
        file["readyForHiddenPush"] = json!([]);
        assert_eq!(serde_json::to_value(&loaded).unwrap(), file);
    }
}
