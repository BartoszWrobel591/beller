use std::collections::BTreeSet;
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
    public_key: [u8; 65],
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

    pub fn public_key(&self) -> &[u8; 65] {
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
}

impl KeysAndPhones {
    fn forget(&mut self, endpoint: &str) {
        self.phones
            .retain(|known| known.endpoint.as_str() != endpoint);
        self.ready_for_hidden_push.remove(endpoint);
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
        let no_phones_yet = KeysAndPhones {
            keys: SigningKeys::generate()?,
            phones: Vec::new(),
            ready_for_hidden_push: BTreeSet::new(),
        };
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
        let has_endpoint = |phone: &&Phone| phone.endpoint.as_str() == endpoint;
        self.locked().phones.iter().find(has_endpoint).cloned()
    }

    pub fn add(&self, phone: Phone) -> Result<()> {
        self.locked().change(|saved| {
            saved
                .phones
                .retain(|known| known.endpoint != phone.endpoint);
            saved.phones.push(phone);
        })
    }

    pub fn renew(&self, replaced_endpoint: &str, renewed: Phone) -> Result<()> {
        let endpoint = renewed.endpoint.as_str().to_owned();
        self.locked().change(|saved| {
            saved.forget(replaced_endpoint);
            saved.forget(&endpoint);
            saved.phones.push(renewed);
            saved.ready_for_hidden_push.insert(endpoint);
        })
    }

    pub fn remove(&self, endpoint: &str) -> Result<()> {
        self.locked().change(|saved| saved.forget(endpoint))
    }

    pub fn ready_for_hidden_push(&self) -> Vec<String> {
        let ready = self.locked().ready_for_hidden_push.clone();
        ready.into_iter().collect()
    }

    pub fn is_ready_for_hidden_push(&self, endpoint: &str) -> bool {
        self.locked().ready_for_hidden_push.contains(endpoint)
    }

    pub fn use_up_readiness(&self, endpoint: &str) -> Result<bool> {
        let mut was_ready = false;
        self.locked().change(|saved| {
            was_ready = saved.ready_for_hidden_push.remove(endpoint);
        })?;
        Ok(was_ready)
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
    const SECRET: &str = "BTBZMqHH6r4Tts7J_aSIgg";

    pub fn phone_with(endpoint: &str) -> Value {
        json!({ "endpoint": endpoint, "p256dh": PUBLIC_KEY, "auth": SECRET, "appUrl": APP })
    }

    pub fn phone() -> Phone {
        serde_json::from_value(phone_with("https://web.push.apple.com/a")).unwrap()
    }

    pub fn no_phones() -> Phones {
        Phones::from(Saved::only_in_memory(KeysAndPhones {
            keys: SigningKeys::generate().unwrap(),
            phones: Vec::new(),
            ready_for_hidden_push: BTreeSet::new(),
        }))
    }

    pub fn phones_with_one() -> Phones {
        let phones = no_phones();
        phones.add(phone()).unwrap();
        phones
    }

    pub fn renewed_phone() -> Phone {
        serde_json::from_value(phone_with("https://web.push.apple.com/renewed")).unwrap()
    }

    #[test]
    fn phone_takes_one_hidden_push_after_each_renewal() {
        let old = phone();
        let phones = phones_with_one();
        assert!(!phones.use_up_readiness(old.endpoint().as_str()).unwrap());

        phones
            .renew(old.endpoint().as_str(), renewed_phone())
            .unwrap();
        assert_eq!(phones.all(), [renewed_phone()]);
        let renewed = renewed_phone().endpoint().as_str().to_owned();
        assert_eq!(phones.ready_for_hidden_push(), [renewed.as_str()]);
        assert!(phones.use_up_readiness(&renewed).unwrap());
        assert!(!phones.use_up_readiness(&renewed).unwrap());

        phones.add(renewed_phone()).unwrap();
        assert!(!phones.is_ready_for_hidden_push(&renewed));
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
