use std::mem;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PhoneId(u64);

impl PhoneId {
    pub fn unique() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

pub struct HiddenPushPermit {
    id: PhoneId,
    phone: Phone,
}

impl HiddenPushPermit {
    pub fn phone(&self) -> &Phone {
        &self.phone
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KnownPhone {
    #[serde(skip, default = "PhoneId::unique")]
    id: PhoneId,
    #[serde(flatten)]
    phone: Phone,
    #[serde(default)]
    ready_for_hidden_push: bool,
    #[serde(skip)]
    replaced_key: Option<PublicKey>,
}

impl KnownPhone {
    fn new(phone: Phone) -> Self {
        Self {
            id: PhoneId::unique(),
            phone,
            ready_for_hidden_push: true,
            replaced_key: None,
        }
    }

    fn change_subscription(&mut self, phone: Phone) {
        if self.phone.public_key != phone.public_key {
            self.replaced_key = Some(self.phone.public_key);
            self.ready_for_hidden_push = true;
        }
        self.phone = phone;
    }
}

#[derive(Serialize, Deserialize)]
struct KeysAndPhones {
    keys: SigningKeys,
    phones: Vec<KnownPhone>,
}

impl KeysAndPhones {
    fn without_phones(keys: SigningKeys) -> Self {
        Self {
            keys,
            phones: Vec::new(),
        }
    }

    fn find(&mut self, is_it: impl Fn(&KnownPhone) -> bool) -> Option<&mut KnownPhone> {
        self.phones.iter_mut().find(|known| is_it(known))
    }

    fn add(&mut self, phone: Phone) -> bool {
        let was_replaced = |known: &KnownPhone| known.replaced_key == Some(phone.public_key);
        if self.phones.iter().any(was_replaced) {
            return false;
        }
        let same_phone = |known: &KnownPhone| {
            known.phone.public_key == phone.public_key || known.phone.endpoint == phone.endpoint
        };
        match self.find(same_phone) {
            Some(known) => {
                known.change_subscription(phone);
                false
            }
            None => {
                self.phones.push(KnownPhone::new(phone));
                true
            }
        }
    }

    fn renew(&mut self, replaced: &str, renewed: Phone) -> Option<PhoneId> {
        self.phones.retain(|known| {
            known.phone.endpoint.as_str() == replaced
                || known.phone.public_key != renewed.public_key
        });
        let Some(known) = self.find(|known| known.phone.endpoint.as_str() == replaced) else {
            self.add(renewed);
            return None;
        };
        known.change_subscription(renewed);
        Some(known.id)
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

    pub fn ids(&self) -> Vec<PhoneId> {
        self.locked().phones.iter().map(|known| known.id).collect()
    }

    pub fn current_subscription(&self, id: PhoneId) -> Option<Phone> {
        let saved = self.locked();
        let known = saved.phones.iter().find(|known| known.id == id)?;
        Some(known.phone.clone())
    }

    pub fn add(&self, phone: Phone) -> Result<bool> {
        self.locked().change(|saved| saved.add(phone))
    }

    pub fn renew(&self, replaced: &str, renewed: Phone) -> Result<Option<PhoneId>> {
        self.locked().change(|saved| saved.renew(replaced, renewed))
    }

    pub fn remove(&self, endpoint: &str) -> Result<()> {
        self.locked().change(|saved| {
            saved
                .phones
                .retain(|known| known.phone.endpoint.as_str() != endpoint)
        })
    }

    pub fn ready_for_hidden_push(&self) -> Vec<PhoneId> {
        let saved = self.locked();
        let ready = saved
            .phones
            .iter()
            .filter(|known| known.ready_for_hidden_push);
        ready.map(|known| known.id).collect()
    }

    pub fn must_renew(&self, endpoint: &str) -> Option<PhoneId> {
        let saved = self.locked();
        let must_renew = |known: &&KnownPhone| {
            known.phone.endpoint.as_str() == endpoint && !known.ready_for_hidden_push
        };
        saved.phones.iter().find(must_renew).map(|known| known.id)
    }

    pub fn take_permit(&self, id: PhoneId) -> Result<Option<HiddenPushPermit>> {
        self.locked().change(|saved| {
            let known = saved.find(|known| known.id == id)?;
            mem::take(&mut known.ready_for_hidden_push).then(|| HiddenPushPermit {
                id,
                phone: known.phone.clone(),
            })
        })
    }

    pub fn give_back(&self, permit: HiddenPushPermit) -> Result<()> {
        self.locked().change(|saved| {
            if let Some(known) = saved.find(|known| known.id == permit.id) {
                known.ready_for_hidden_push = true;
            }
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

    pub fn renewed_phone() -> Phone {
        let mut renewed = phone_with("https://web.push.apple.com/renewed");
        renewed["p256dh"] = json!(RENEWED_PUBLIC_KEY);
        serde_json::from_value(renewed).unwrap()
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
        file["phones"][0]["readyForHiddenPush"] = json!(false);
        assert_eq!(serde_json::to_value(&loaded).unwrap(), file);
    }
}
