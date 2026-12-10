//! ML-DSA ([FIPS 204]) keys. **Experimental.**
//!
//! Keys use the encodings of [RFC 9881]: a public key is a DER
//! `SubjectPublicKeyInfo`, a secret key is a DER PKCS#8 `OneAsymmetricKey` that
//! holds the 32 byte seed. On the wire they travel in the `PKIX` and `PKCS8`
//! key types proposed in [libp2p/specs#711], which has not been merged, so the
//! format may still change.
//!
//! The DER is not parsed. Each parameter set has exactly one valid header, and
//! the input must start with it and have the exact length.
//!
//! [FIPS 204]: https://csrc.nist.gov/pubs/fips/204/final
//! [RFC 9881]: https://www.rfc-editor.org/rfc/rfc9881
//! [libp2p/specs#711]: https://github.com/libp2p/specs/pull/711

use core::{cmp, fmt, hash};

use ml_dsa::{
    EncodedVerifyingKey, MlDsa44, MlDsa65, MlDsa87, MlDsaParams, Signature, SigningKey,
    VerifyingKey,
    signature::{Keypair as _, Signer, Verifier},
};
use zeroize::Zeroize;

use super::error::{DecodingError, SigningError};

/// Length of the seed an ML-DSA key is derived from.
pub const SEED_LEN: usize = 32;

/// Length of the DER header in front of the raw key, for both encodings.
const DER_HEADER_LEN: usize = 22;

/// `AlgorithmIdentifier` without the last OID byte, which selects the
/// parameter set. The parameters field is absent, as RFC 9881 requires.
const ALGORITHM_ID: [u8; 12] = [
    0x30, 0x0b, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03,
];

/// An ML-DSA parameter set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum ParameterSet {
    /// ML-DSA-44, NIST security category 2.
    MlDsa44,
    /// ML-DSA-65, NIST security category 3.
    MlDsa65,
    /// ML-DSA-87, NIST security category 5.
    MlDsa87,
}

impl ParameterSet {
    const ALL: [ParameterSet; 3] = [
        ParameterSet::MlDsa44,
        ParameterSet::MlDsa65,
        ParameterSet::MlDsa87,
    ];

    /// Length of a raw public key in bytes.
    pub const fn public_key_len(self) -> usize {
        match self {
            ParameterSet::MlDsa44 => 1312,
            ParameterSet::MlDsa65 => 1952,
            ParameterSet::MlDsa87 => 2592,
        }
    }

    /// Length of a signature in bytes.
    pub const fn signature_len(self) -> usize {
        match self {
            ParameterSet::MlDsa44 => 2420,
            ParameterSet::MlDsa65 => 3309,
            ParameterSet::MlDsa87 => 4627,
        }
    }

    /// Last byte of the OID `2.16.840.1.101.3.4.3.x`.
    const fn oid_suffix(self) -> u8 {
        match self {
            ParameterSet::MlDsa44 => 0x11,
            ParameterSet::MlDsa65 => 0x12,
            ParameterSet::MlDsa87 => 0x13,
        }
    }

    /// The `SubjectPublicKeyInfo` bytes in front of the raw public key.
    fn spki_header(self) -> [u8; DER_HEADER_LEN] {
        // The BIT STRING holds one byte of unused bits and the key. The outer
        // SEQUENCE holds the algorithm identifier (13 bytes) and the BIT STRING
        // with its four header bytes.
        let bit_string_len = self.public_key_len() + 1;
        let sequence_len = ALGORITHM_ID.len() + 1 + 4 + bit_string_len;

        let mut header = [0u8; DER_HEADER_LEN];
        header[..2].copy_from_slice(&[0x30, 0x82]);
        header[2..4].copy_from_slice(&der_len(sequence_len));
        header[4..16].copy_from_slice(&ALGORITHM_ID);
        header[16] = self.oid_suffix();
        header[17..19].copy_from_slice(&[0x03, 0x82]);
        header[19..21].copy_from_slice(&der_len(bit_string_len));
        // header[21] is the number of unused bits, zero.
        header
    }

    /// The PKCS#8 bytes in front of the seed (the `seed` choice of RFC 9881).
    fn pkcs8_header(self) -> [u8; DER_HEADER_LEN] {
        let mut header = [0u8; DER_HEADER_LEN];
        // SEQUENCE (52 bytes), version 0.
        header[..5].copy_from_slice(&[0x30, 0x34, 0x02, 0x01, 0x00]);
        header[5..17].copy_from_slice(&ALGORITHM_ID);
        header[17] = self.oid_suffix();
        // OCTET STRING (34 bytes) holding `[0] IMPLICIT OCTET STRING` (32 bytes).
        header[18..].copy_from_slice(&[0x04, 0x22, 0x80, 0x20]);
        header
    }
}

impl fmt::Display for ParameterSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ParameterSet::MlDsa44 => "ML-DSA-44",
            ParameterSet::MlDsa65 => "ML-DSA-65",
            ParameterSet::MlDsa87 => "ML-DSA-87",
        })
    }
}

/// A two byte DER length. Every length used here is between 256 and 65535.
fn der_len(len: usize) -> [u8; 2] {
    u16::try_from(len)
        .expect("ML-DSA encodings are shorter than 64 KiB")
        .to_be_bytes()
}

/// Runs `$body` on the key inside any variant of `$inner`.
macro_rules! with_key {
    ($inner:ident, $value:expr, |$key:ident| $body:expr) => {
        match $value {
            $inner::MlDsa44($key) => $body,
            $inner::MlDsa65($key) => $body,
            $inner::MlDsa87($key) => $body,
        }
    };
}

/// An ML-DSA keypair.
#[derive(Clone)]
pub struct Keypair {
    secret: SecretKey,
    public: PublicKey,
}

impl Keypair {
    /// Generate a new random ML-DSA keypair.
    #[cfg(feature = "rand")]
    pub fn generate(parameter_set: ParameterSet) -> Keypair {
        Keypair::from(SecretKey::generate(parameter_set))
    }

    /// Sign a message using the private key of this keypair.
    pub fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, SigningError> {
        self.secret.sign(msg)
    }

    /// Get the public key of this keypair.
    pub fn public(&self) -> &PublicKey {
        &self.public
    }

    /// Get the secret key of this keypair.
    pub fn secret(&self) -> &SecretKey {
        &self.secret
    }

    /// The parameter set of this keypair.
    pub fn parameter_set(&self) -> ParameterSet {
        self.public.parameter_set()
    }
}

impl fmt::Debug for Keypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keypair")
            .field("public", &self.public)
            .finish()
    }
}

/// Promote an ML-DSA secret key into a keypair.
impl From<SecretKey> for Keypair {
    fn from(secret: SecretKey) -> Keypair {
        let public = secret.public();
        Keypair { secret, public }
    }
}

/// Demote an ML-DSA keypair to a secret key.
impl From<Keypair> for SecretKey {
    fn from(kp: Keypair) -> SecretKey {
        kp.secret
    }
}

#[derive(Clone)]
enum SigningInner {
    MlDsa44(SigningKey<MlDsa44>),
    MlDsa65(SigningKey<MlDsa65>),
    MlDsa87(SigningKey<MlDsa87>),
}

/// An ML-DSA secret key.
#[derive(Clone)]
pub struct SecretKey(SigningInner);

impl SecretKey {
    /// Generate a new random ML-DSA secret key.
    #[cfg(feature = "rand")]
    pub fn generate(parameter_set: ParameterSet) -> SecretKey {
        use rand::Rng;

        let mut seed = [0u8; SEED_LEN];
        let mut rng = rand::make_rng::<rand::rngs::StdRng>();
        rng.fill_bytes(&mut seed);
        let key = SecretKey::from_seed(parameter_set, &seed);
        seed.zeroize();
        key
    }

    /// Derive a secret key from its 32 byte seed (FIPS 204, `ML-DSA.KeyGen_internal`),
    /// zeroing the input on success.
    pub fn try_from_seed(
        parameter_set: ParameterSet,
        mut seed: impl AsMut<[u8]>,
    ) -> Result<SecretKey, DecodingError> {
        let seed_bytes = seed.as_mut();
        let array = <[u8; SEED_LEN]>::try_from(&*seed_bytes).map_err(|_| {
            DecodingError::failed_to_parse::<core::convert::Infallible, _>(
                "ML-DSA seed, expected 32 bytes",
                None,
            )
        });
        let mut array = array?;
        let key = SecretKey::from_seed(parameter_set, &array);
        array.zeroize();
        seed_bytes.zeroize();
        Ok(key)
    }

    fn from_seed(parameter_set: ParameterSet, seed: &[u8; SEED_LEN]) -> SecretKey {
        let mut seed = ml_dsa::Seed::from(*seed);
        let inner = match parameter_set {
            ParameterSet::MlDsa44 => SigningInner::MlDsa44(SigningKey::from_seed(&seed)),
            ParameterSet::MlDsa65 => SigningInner::MlDsa65(SigningKey::from_seed(&seed)),
            ParameterSet::MlDsa87 => SigningInner::MlDsa87(SigningKey::from_seed(&seed)),
        };
        seed.zeroize();
        SecretKey(inner)
    }

    /// The seed this key was derived from.
    pub fn to_seed(&self) -> [u8; SEED_LEN] {
        with_key!(SigningInner, &self.0, |key| key.to_seed().into())
    }

    /// The parameter set of this key.
    pub fn parameter_set(&self) -> ParameterSet {
        match self.0 {
            SigningInner::MlDsa44(_) => ParameterSet::MlDsa44,
            SigningInner::MlDsa65(_) => ParameterSet::MlDsa65,
            SigningInner::MlDsa87(_) => ParameterSet::MlDsa87,
        }
    }

    /// Sign a message with this secret key.
    ///
    /// This is the deterministic variant of `ML-DSA.Sign` with an empty context
    /// string, so signing needs no source of randomness. Hedged signatures made
    /// by other implementations verify the same way.
    pub fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, SigningError> {
        with_key!(SigningInner, &self.0, |key| key
            .try_sign(msg)
            .map(|signature| signature.encode().to_vec())
            .map_err(|e| SigningError::new("ML-DSA signing failed").source(e)))
    }

    /// Encode the secret key as DER PKCS#8, in the seed-only form of RFC 9881.
    pub fn encode_pkcs8_der(&self) -> Vec<u8> {
        let mut seed = self.to_seed();
        let der = [&self.parameter_set().pkcs8_header()[..], &seed[..]].concat();
        seed.zeroize();
        der
    }

    /// Decode a secret key from DER PKCS#8, zeroing the input on success.
    ///
    /// Only the seed-only form is accepted. RFC 9881 also defines an expanded
    /// key form and a form with both; keys in those forms are rejected.
    pub fn try_decode_pkcs8_der(der: &mut [u8]) -> Result<SecretKey, DecodingError> {
        let parameter_set = ParameterSet::ALL
            .into_iter()
            .find(|set| {
                der.len() == DER_HEADER_LEN + SEED_LEN && der.starts_with(&set.pkcs8_header())
            })
            .ok_or_else(|| {
                DecodingError::failed_to_parse::<core::convert::Infallible, _>(
                    "ML-DSA secret key, expected seed-only PKCS#8 DER",
                    None,
                )
            })?;
        let key = SecretKey::try_from_seed(parameter_set, &mut der[DER_HEADER_LEN..])?;
        der.zeroize();
        Ok(key)
    }

    fn public(&self) -> PublicKey {
        PublicKey(match &self.0 {
            SigningInner::MlDsa44(key) => VerifyingInner::MlDsa44(key.verifying_key()),
            SigningInner::MlDsa65(key) => VerifyingInner::MlDsa65(key.verifying_key()),
            SigningInner::MlDsa87(key) => VerifyingInner::MlDsa87(key.verifying_key()),
        })
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretKey({})", self.parameter_set())
    }
}

#[derive(Clone)]
enum VerifyingInner {
    MlDsa44(VerifyingKey<MlDsa44>),
    MlDsa65(VerifyingKey<MlDsa65>),
    MlDsa87(VerifyingKey<MlDsa87>),
}

/// An ML-DSA public key.
#[derive(Clone)]
pub struct PublicKey(VerifyingInner);

impl PublicKey {
    /// Verify an ML-DSA signature on a message using the public key.
    ///
    /// The context string is empty.
    #[must_use]
    pub fn verify(&self, msg: &[u8], sig: &[u8]) -> bool {
        with_key!(VerifyingInner, &self.0, |key| verify(key, msg, sig))
    }

    /// The parameter set of this key.
    pub fn parameter_set(&self) -> ParameterSet {
        match self.0 {
            VerifyingInner::MlDsa44(_) => ParameterSet::MlDsa44,
            VerifyingInner::MlDsa65(_) => ParameterSet::MlDsa65,
            VerifyingInner::MlDsa87(_) => ParameterSet::MlDsa87,
        }
    }

    /// The raw public key (FIPS 204, `pkEncode`), without any container.
    pub fn to_bytes(&self) -> Vec<u8> {
        with_key!(VerifyingInner, &self.0, |key| key.encode().to_vec())
    }

    /// Parse a raw public key of the given parameter set.
    pub fn try_from_bytes(
        parameter_set: ParameterSet,
        bytes: &[u8],
    ) -> Result<PublicKey, DecodingError> {
        let inner = match parameter_set {
            ParameterSet::MlDsa44 => decode_raw(bytes).map(VerifyingInner::MlDsa44),
            ParameterSet::MlDsa65 => decode_raw(bytes).map(VerifyingInner::MlDsa65),
            ParameterSet::MlDsa87 => decode_raw(bytes).map(VerifyingInner::MlDsa87),
        };
        inner.map(PublicKey).ok_or_else(|| {
            DecodingError::failed_to_parse::<core::convert::Infallible, _>(
                "ML-DSA public key, wrong length",
                None,
            )
        })
    }

    /// Encode the public key as a DER `SubjectPublicKeyInfo` (RFC 9881).
    pub fn encode_der(&self) -> Vec<u8> {
        [
            &self.parameter_set().spki_header()[..],
            &self.to_bytes()[..],
        ]
        .concat()
    }

    /// Decode a public key from a DER `SubjectPublicKeyInfo` (RFC 9881).
    ///
    /// The parameter set comes from the algorithm identifier and is never
    /// guessed from the length.
    pub fn try_decode_der(der: &[u8]) -> Result<PublicKey, DecodingError> {
        let parameter_set = ParameterSet::ALL
            .into_iter()
            .find(|set| {
                der.len() == DER_HEADER_LEN + set.public_key_len()
                    && der.starts_with(&set.spki_header())
            })
            .ok_or_else(|| {
                DecodingError::failed_to_parse::<core::convert::Infallible, _>(
                    "ML-DSA public key, expected SubjectPublicKeyInfo DER",
                    None,
                )
            })?;
        PublicKey::try_from_bytes(parameter_set, &der[DER_HEADER_LEN..])
    }
}

fn decode_raw<P: MlDsaParams>(bytes: &[u8]) -> Option<VerifyingKey<P>> {
    let encoded = EncodedVerifyingKey::<P>::try_from(bytes).ok()?;
    Some(VerifyingKey::decode(&encoded))
}

fn verify<P: MlDsaParams>(key: &VerifyingKey<P>, msg: &[u8], sig: &[u8]) -> bool {
    Signature::<P>::try_from(sig).is_ok_and(|sig| key.verify(msg, &sig).is_ok())
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The key is 1312 bytes or more, so only its start is printed.
        write!(f, "PublicKey({}: ", self.parameter_set())?;
        for byte in self.to_bytes().iter().take(8) {
            write!(f, "{byte:02x}")?;
        }
        f.write_str("..)")
    }
}

impl PublicKey {
    /// Runs `f` on the raw key bytes without allocating.
    fn with_raw<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        with_key!(VerifyingInner, &self.0, |key| f(key.encode().as_slice()))
    }
}

impl cmp::PartialEq for PublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == cmp::Ordering::Equal
    }
}

impl cmp::Eq for PublicKey {}

impl hash::Hash for PublicKey {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.parameter_set().hash(state);
        self.with_raw(|raw| raw.hash(state));
    }
}

impl cmp::PartialOrd for PublicKey {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Keys are ordered by parameter set, then by their raw bytes.
impl cmp::Ord for PublicKey {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        self.parameter_set()
            .cmp(&other.parameter_set())
            .then_with(|| self.with_raw(|a| other.with_raw(|b| a.cmp(b))))
    }
}

#[cfg(test)]
mod tests {
    use hex_literal::hex;

    use super::*;

    /// The seed `00 01 .. 1f` used for the vectors below.
    fn vector_seed() -> [u8; SEED_LEN] {
        core::array::from_fn(|i| u8::try_from(i).unwrap())
    }

    fn vector_key(parameter_set: ParameterSet) -> Keypair {
        SecretKey::try_from_seed(parameter_set, vector_seed())
            .unwrap()
            .into()
    }

    // Produced by the Go 1.27.3 standard library (`crypto/mldsa`, `crypto/x509`)
    // from the seed `00 01 .. 1f`.
    const GO_SPKI_HEADERS: [(ParameterSet, [u8; 22]); 3] = [
        (
            ParameterSet::MlDsa44,
            hex!("30820532300b06096086480165030403110382052100"),
        ),
        (
            ParameterSet::MlDsa65,
            hex!("308207b2300b0609608648016503040312038207a100"),
        ),
        (
            ParameterSet::MlDsa87,
            hex!("30820a32300b060960864801650304031303820a2100"),
        ),
    ];

    const GO_PKCS8: [(ParameterSet, [u8; 54]); 3] = [
        (
            ParameterSet::MlDsa44,
            hex!(
                "3034020100300b060960864801650304031104228020000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
            ),
        ),
        (
            ParameterSet::MlDsa65,
            hex!(
                "3034020100300b060960864801650304031204228020000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
            ),
        ),
        (
            ParameterSet::MlDsa87,
            hex!(
                "3034020100300b060960864801650304031304228020000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
            ),
        ),
    ];

    #[test]
    fn public_key_der_matches_go() {
        for (parameter_set, header) in GO_SPKI_HEADERS {
            let der = vector_key(parameter_set).public().encode_der();

            assert_eq!(der.len(), 22 + parameter_set.public_key_len());
            assert_eq!(der[..22], header, "{parameter_set}");
        }
    }

    #[test]
    fn secret_key_der_matches_go() {
        for (parameter_set, pkcs8) in GO_PKCS8 {
            let key = vector_key(parameter_set);

            assert_eq!(key.secret().encode_pkcs8_der(), pkcs8, "{parameter_set}");
        }
    }

    #[test]
    fn secret_key_der_roundtrip_zeroes_the_input() {
        for (parameter_set, pkcs8) in GO_PKCS8 {
            let mut der = pkcs8;

            let key = SecretKey::try_decode_pkcs8_der(&mut der).unwrap();

            assert_eq!(key.parameter_set(), parameter_set);
            assert_eq!(key.to_seed(), vector_seed());
            assert_eq!(der, [0u8; 54]);
        }
    }

    #[test]
    fn public_key_der_roundtrip() {
        for parameter_set in ParameterSet::ALL {
            let public = vector_key(parameter_set).public().clone();

            let decoded = PublicKey::try_decode_der(&public.encode_der()).unwrap();

            assert_eq!(decoded, public);
            assert_eq!(decoded.parameter_set(), parameter_set);
            assert_eq!(decoded.to_bytes().len(), parameter_set.public_key_len());
        }
    }

    #[test]
    fn verifies_a_signature_made_by_go() {
        // Go signs hedged, so this is one valid signature of many.
        let signature = include_bytes!("test/go-mldsa65-libp2p.sig");
        let public = vector_key(ParameterSet::MlDsa65).public().clone();

        assert!(public.verify(b"libp2p", signature));
        assert!(!public.verify(b"libp2q", signature));
    }

    #[test]
    fn signs_and_verifies() {
        for parameter_set in ParameterSet::ALL {
            let key = vector_key(parameter_set);

            let signature = key.sign(b"libp2p").unwrap();

            assert_eq!(signature.len(), parameter_set.signature_len());
            assert!(key.public().verify(b"libp2p", &signature));
            assert!(!key.public().verify(b"other message", &signature));
        }
    }

    #[test]
    fn rejects_a_signature_from_another_key_or_parameter_set() {
        let signature = vector_key(ParameterSet::MlDsa65).sign(b"libp2p").unwrap();
        let other_key: Keypair = SecretKey::try_from_seed(ParameterSet::MlDsa65, [7u8; 32])
            .unwrap()
            .into();

        assert!(!other_key.public().verify(b"libp2p", &signature));
        assert!(
            !vector_key(ParameterSet::MlDsa44)
                .public()
                .verify(b"libp2p", &signature)
        );
    }

    #[test]
    fn rejects_malformed_signatures() {
        let key = vector_key(ParameterSet::MlDsa65);
        let signature = key.sign(b"libp2p").unwrap();
        let mut flipped = signature.clone();
        flipped[100] ^= 1;

        assert!(!key.public().verify(b"libp2p", &[]));
        assert!(!key.public().verify(b"libp2p", &signature[..3308]));
        assert!(
            !key.public()
                .verify(b"libp2p", &[&signature[..], &[0]].concat())
        );
        assert!(!key.public().verify(b"libp2p", &flipped));
    }

    #[test]
    fn rejects_non_canonical_public_key_der() {
        let der = vector_key(ParameterSet::MlDsa65).public().encode_der();

        // Trailing byte.
        assert!(PublicKey::try_decode_der(&[&der[..], &[0]].concat()).is_err());
        // Truncated key.
        assert!(PublicKey::try_decode_der(&der[..der.len() - 1]).is_err());
        // ML-DSA-44 algorithm identifier in front of an ML-DSA-65 key.
        let mut wrong_oid = der.clone();
        wrong_oid[16] = 0x11;
        assert!(PublicKey::try_decode_der(&wrong_oid).is_err());
        // Unused bits in the BIT STRING.
        let mut unused_bits = der.clone();
        unused_bits[21] = 1;
        assert!(PublicKey::try_decode_der(&unused_bits).is_err());
        // An explicit NULL parameters field, which RFC 9881 forbids.
        let null_parameters = [
            &hex!("308207b4300d06096086480165030403120500038207a100")[..],
            &der[22..],
        ]
        .concat();
        assert!(PublicKey::try_decode_der(&null_parameters).is_err());
        // An Ed25519 SubjectPublicKeyInfo.
        let ed25519 = hex!(
            "302a300506032b6570032100d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        );
        assert!(PublicKey::try_decode_der(&ed25519).is_err());
        assert!(PublicKey::try_decode_der(&[]).is_err());
    }

    #[test]
    fn rejects_secret_keys_that_are_not_seed_only() {
        let (_, pkcs8) = GO_PKCS8[1];

        // Trailing byte and truncation.
        assert!(SecretKey::try_decode_pkcs8_der(&mut [&pkcs8[..], &[0]].concat()).is_err());
        assert!(SecretKey::try_decode_pkcs8_der(&mut pkcs8[..53].to_vec()).is_err());
        // Unknown parameter set.
        let mut wrong_oid = pkcs8;
        wrong_oid[17] = 0x14;
        assert!(SecretKey::try_decode_pkcs8_der(&mut wrong_oid).is_err());
        // The seed in a plain OCTET STRING, which is how the expanded key
        // form is tagged.
        let mut wrong_tag = pkcs8;
        wrong_tag[20] = 0x04;
        assert!(SecretKey::try_decode_pkcs8_der(&mut wrong_tag).is_err());
    }

    #[test]
    fn rejects_hash_ml_dsa_object_identifiers() {
        // HashML-DSA has object identifiers of its own, 2.16.840.1.101.3.4.3.32
        // to .34, where pure ML-DSA has .17 to .19. A container that carries
        // one is well formed but is not a key of this profile.
        const HASH_ML_DSA_OFFSET: u8 = 0x20 - 0x11;

        for (parameter_set, pkcs8) in GO_PKCS8 {
            let mut spki = vector_key(parameter_set).public().encode_der();
            spki[16] += HASH_ML_DSA_OFFSET;
            let mut pkcs8 = pkcs8;
            pkcs8[17] += HASH_ML_DSA_OFFSET;

            assert!((0x20..=0x22).contains(&spki[16]));
            assert!((0x20..=0x22).contains(&pkcs8[17]));
            assert!(PublicKey::try_decode_der(&spki).is_err());
            assert!(SecretKey::try_decode_pkcs8_der(&mut pkcs8).is_err());
        }
    }

    #[test]
    fn public_keys_compare_and_hash_by_parameter_set_and_bytes() {
        use std::collections::HashSet;

        let a = vector_key(ParameterSet::MlDsa65).public().clone();
        let same = PublicKey::try_decode_der(&a.encode_der()).unwrap();
        let other_seed: Keypair = SecretKey::try_from_seed(ParameterSet::MlDsa65, [7u8; 32])
            .unwrap()
            .into();
        let other_set = vector_key(ParameterSet::MlDsa44).public().clone();

        assert_eq!(a, same);
        assert_ne!(&a, other_seed.public());
        assert_ne!(a, other_set);
        assert!(other_set < a);
        assert_eq!(
            HashSet::from([a.clone(), same, other_set, other_seed.public().clone()]).len(),
            3
        );
    }

    #[test]
    fn seed_must_be_32_bytes() {
        assert!(SecretKey::try_from_seed(ParameterSet::MlDsa65, [0u8; 31]).is_err());
        assert!(SecretKey::try_from_seed(ParameterSet::MlDsa65, [0u8; 33]).is_err());
    }

    #[test]
    fn raw_public_key_must_match_the_parameter_set() {
        let raw = vector_key(ParameterSet::MlDsa65).public().to_bytes();

        assert!(PublicKey::try_from_bytes(ParameterSet::MlDsa65, &raw).is_ok());
        assert!(PublicKey::try_from_bytes(ParameterSet::MlDsa44, &raw).is_err());
        assert!(PublicKey::try_from_bytes(ParameterSet::MlDsa87, &raw).is_err());
    }

    #[test]
    #[cfg(feature = "rand")]
    fn generated_keys_differ_and_sign() {
        let a = Keypair::generate(ParameterSet::MlDsa65);
        let b = Keypair::generate(ParameterSet::MlDsa65);

        assert_ne!(a.public(), b.public());
        assert!(a.public().verify(b"msg", &a.sign(b"msg").unwrap()));
    }

    #[test]
    fn debug_output_does_not_contain_the_seed() {
        let key = vector_key(ParameterSet::MlDsa65);

        let debug = format!("{key:?} {:?}", key.secret());

        assert!(!debug.contains("0001020304"));
        assert!(debug.contains("ML-DSA-65"));
    }
}
