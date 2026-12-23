//! SHRINCS hash-based signature scheme (NUT-XX, leaf version `0x01`)
//!
//! Pure-Rust SHA-256 implementation matching
//! `SHRINCS/shrincs-bip` at commit `ab78e53e09736576adc53a76a0e6aa0efbc8b6b7`.

use core::fmt;
use std::str::FromStr;

use bitcoin::hashes::{hmac, sha256, Hash, HashEngine, HmacEngine};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::{Zeroize, ZeroizeOnDrop};

use super::Error;
use crate::util::hex;

/// Length of a SHRINCS public key in bytes (`pk_seed || sl_root || sf_root`)
pub const SHRINCS_PUBKEY_LEN: usize = 48;
/// Length of a SHRINCS serialized secret key in bytes
pub const SHRINCS_SECKEY_LEN: usize = 82;
/// Length of the seed input to [`shrincs_keygen`] in bytes
pub const SHRINCS_KEY_SEED_LEN: usize = 48;
/// NUT-13 type `0x05` stateful tree structure: unbalanced, depth 31
pub const SHRINCS_NUT13_SF_STRUCTURE: [u8; 2] = [0x00, 0x1f];
/// Domain context passed to `shrincs_verify` / `shrincs_sign` for NUT-XX leaves
pub const SHRINCS_SCRIPT_CTX: &[u8] = b"Cashu_NutrootScript";

// Parameters
const WOTS_C_CHAIN_BITS: usize = 4;
const WOTS_TW_CHAIN_BITS: usize = 4;
const SPHX_LAYER_COUNT: usize = 5;
const SPHX_XMSS_HEIGHT: usize = 9;
const SPHX_FORS_HEIGHT: usize = 13;
const SPHX_FORS_COUNT: usize = 10;
const FXMSS_HEIGHT: u8 = 255;
const BXMSS_MAX_DEPTH: u8 = 64;
const FXMSS_INDEX_BITS: usize = 64;

// Derived constants
const WOTS_TW_CHAIN_COUNT1: usize = 32;
const WOTS_TW_CHECKSUM_MAX: usize = WOTS_TW_CHAIN_COUNT1 * ((1 << WOTS_TW_CHAIN_BITS) - 1); // 480
const WOTS_TW_CHAIN_COUNT2: usize = 3;
const WOTS_TW_CHAIN_COUNT: usize = WOTS_TW_CHAIN_COUNT1 + WOTS_TW_CHAIN_COUNT2; // 35
const WOTS_TW_CHAINS_SIZE: usize = WOTS_TW_CHAIN_COUNT * 16; // 560

const WOTS_C_CHAIN_COUNT: usize = 32;
const WOTS_C_CHAINS_SIZE: usize = WOTS_C_CHAIN_COUNT * 16; // 512
const WOTS_C_CONSTANT_SUM: usize = 240;

const SPHX_XMSS_SIGNATURE_SIZE: usize = WOTS_TW_CHAINS_SIZE + 16 * SPHX_XMSS_HEIGHT; // 704
const HYPERTREE_SIGNATURE_SIZE: usize = SPHX_LAYER_COUNT * SPHX_XMSS_SIGNATURE_SIZE; // 3520
const FXMSS_SIGNATURE_SIZE_MIN: usize = 2 + WOTS_C_CHAINS_SIZE + 16; // 530
const FXMSS_SIGNATURE_SIZE_MAX: usize = 2 + WOTS_C_CHAINS_SIZE + 16 * (FXMSS_HEIGHT as usize); // 4594
const SHRINCS_SF_SIGNATURE_SIZE_MIN: usize = 1 + 16 + 1 + FXMSS_SIGNATURE_SIZE_MIN; // 548
const SHRINCS_SF_SIGNATURE_SIZE_MAX: usize = 1 + 16 + 8 + FXMSS_SIGNATURE_SIZE_MAX; // 4619

const FORS_DIGEST_SIZE: usize = (SPHX_FORS_COUNT * SPHX_FORS_HEIGHT).div_ceil(8); // 17
const FORS_SIGNATURE_SIZE: usize = 16 * SPHX_FORS_COUNT * (SPHX_FORS_HEIGHT + 1); // 2240
const SPHX_TREE_INDEX_BITS: usize = SPHX_XMSS_HEIGHT * (SPHX_LAYER_COUNT - 1); // 36
const SPHX_DIGEST_TREE_INDEX_SIZE: usize = SPHX_TREE_INDEX_BITS.div_ceil(8); // 5
const SPHX_DIGEST_LEAF_INDEX_SIZE: usize = SPHX_XMSS_HEIGHT.div_ceil(8); // 2
const SPHX_DIGEST_PREFIX_SIZE: usize =
    FORS_DIGEST_SIZE + SPHX_DIGEST_TREE_INDEX_SIZE + SPHX_DIGEST_LEAF_INDEX_SIZE; // 24
const SPHX_SIGNATURE_SIZE: usize = 16 + FORS_SIGNATURE_SIZE + HYPERTREE_SIGNATURE_SIZE; // 5776

/// Exact byte length of a stateless SHRINCS signature
pub const SHRINCS_SL_SIGNATURE_SIZE: usize = 1 + SPHX_SIGNATURE_SIZE; // 5777

// FXMSS structure types
const FXMSS_SHAPE_UNBALANCED: u8 = 0;
const FXMSS_SHAPE_BALANCED: u8 = 1;

// ADRS type flags
const SL_WOTS_TW_HASH: u8 = 0;
const SL_WOTS_TW_PK: u8 = 1;
const SL_XMSS_TREE: u8 = 2;
const SL_FORS_TREE: u8 = 3;
const SL_FORS_ROOTS: u8 = 4;
const SL_WOTS_TW_PRF: u8 = 5;
const SL_FORS_PRF: u8 = 6;
const SF_WOTS_C_HASH: u8 = 16;
const SF_WOTS_C_PK: u8 = 17;
const SF_FXMSS_TREE: u8 = 18;
const SF_WOTS_C_PRF: u8 = 21;
const SF_WOTS_C_GRIND: u8 = 22;

const ZERO_48: [u8; 48] = [0u8; 48];

/// A 48-byte SHRINCS public key (`pk_seed || sl_root || sf_root`)
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ShrincsPublicKey([u8; SHRINCS_PUBKEY_LEN]);

impl ShrincsPublicKey {
    /// Wrap a 48-byte public key
    pub const fn from_bytes(bytes: [u8; SHRINCS_PUBKEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Parse a 48-byte public key from a slice
    pub fn from_slice(slice: &[u8]) -> Result<Self, Error> {
        let bytes: [u8; SHRINCS_PUBKEY_LEN] = slice
            .try_into()
            .map_err(|_| Error::MalformedLeaf("SHRINCS key must be 48 bytes"))?;
        Ok(Self(bytes))
    }

    /// The raw 48-byte encoding
    pub const fn as_bytes(&self) -> &[u8; SHRINCS_PUBKEY_LEN] {
        &self.0
    }

    /// Return the 48-byte array by value
    pub const fn to_bytes(&self) -> [u8; SHRINCS_PUBKEY_LEN] {
        self.0
    }
}

impl fmt::Debug for ShrincsPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShrincsPublicKey({})", hex::encode(self.0))
    }
}

impl fmt::Display for ShrincsPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl FromStr for ShrincsPublicKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = hex::decode(s).map_err(|_| Error::MalformedLeaf("invalid SHRINCS key hex"))?;
        Self::from_slice(&bytes)
    }
}

impl Serialize for ShrincsPublicKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ShrincsPublicKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::from_str(&s).map_err(serde::de::Error::custom)
    }
}

/// An 82-byte SHRINCS secret key (`sk_seed || sk_prf || pk_seed || sl_root || sf_structure || sf_root`)
#[derive(Clone, PartialEq, Eq)]
pub struct ShrincsSecretKey([u8; SHRINCS_SECKEY_LEN]);

impl Drop for ShrincsSecretKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl ZeroizeOnDrop for ShrincsSecretKey {}

impl ShrincsSecretKey {
    /// Wrap a validated 82-byte secret key
    pub fn from_bytes(bytes: [u8; SHRINCS_SECKEY_LEN]) -> Result<Self, Error> {
        validate_sf_structure([bytes[64], bytes[65]])?;
        Ok(Self(bytes))
    }

    /// Parse a validated 82-byte secret key from a slice
    pub fn from_slice(slice: &[u8]) -> Result<Self, Error> {
        let bytes: [u8; SHRINCS_SECKEY_LEN] = slice
            .try_into()
            .map_err(|_| Error::Shrincs("SHRINCS secret key must be 82 bytes"))?;
        Self::from_bytes(bytes)
    }

    /// Raw 82-byte representation
    pub fn as_bytes(&self) -> &[u8; SHRINCS_SECKEY_LEN] {
        &self.0
    }

    /// Extract the corresponding 48-byte [`ShrincsPublicKey`]
    pub fn public_key(&self) -> ShrincsPublicKey {
        let mut pk = [0u8; SHRINCS_PUBKEY_LEN];
        pk[0..32].copy_from_slice(&self.0[32..64]);
        pk[32..48].copy_from_slice(&self.0[66..82]);
        ShrincsPublicKey(pk)
    }

    /// The 2-byte stateful tree structure `[shape, depth]`
    pub fn sf_structure(&self) -> [u8; 2] {
        [self.0[64], self.0[65]]
    }

    /// Sign `message` on the stateless SLH-DSA path with context `ctx`
    ///
    /// Pass `opt_rand = Some(rand_bytes)` for hedged signing or `None` for
    /// deterministic signing.
    pub fn sign_stateless(
        &self,
        message: &[u8],
        ctx: &[u8],
        opt_rand: Option<[u8; 16]>,
    ) -> Result<Vec<u8>, Error> {
        shrincs_sign(message, ctx, self, None, opt_rand)
    }

    /// Sign `message` on the stateful FXMSS path at `state_ctr` with context `ctx`
    ///
    /// **SECURITY**: Never sign two different `(message, ctx)` pairs with the
    /// same `state_ctr`. Falls back to the stateless path if `state_ctr` is
    /// out of range for the key's `sf_structure`.
    pub fn sign_stateful(
        &self,
        message: &[u8],
        ctx: &[u8],
        state_ctr: u64,
        opt_rand: Option<[u8; 16]>,
    ) -> Result<Vec<u8>, Error> {
        shrincs_sign(message, ctx, self, Some(state_ctr), opt_rand)
    }
}

impl fmt::Debug for ShrincsSecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ShrincsSecretKey([REDACTED])")
    }
}

impl FromStr for ShrincsSecretKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = hex::decode(s).map_err(|_| Error::Shrincs("invalid SHRINCS secret key hex"))?;
        Self::from_slice(&bytes)
    }
}

/// Generate a SHRINCS keypair from a 48-byte `seed` and 2-byte `sf_structure`
pub fn shrincs_keygen(
    seed: &[u8; SHRINCS_KEY_SEED_LEN],
    sf_structure: [u8; 2],
) -> Result<(ShrincsSecretKey, ShrincsPublicKey), Error> {
    let (tree_balanced, tree_depth) = validate_sf_structure(sf_structure)?;

    let sk_seed: [u8; 16] = slice16(&seed[0..16]);
    let sk_prf: [u8; 16] = slice16(&seed[16..32]);
    let pk_seed: [u8; 16] = slice16(&seed[32..48]);

    let sl_root = xmss_node(
        &sk_seed,
        0,
        SPHX_XMSS_HEIGHT as u32,
        &pk_seed,
        (SPHX_LAYER_COUNT - 1) as u8,
        0,
    );
    let sf_root = fxmss_node(
        &sk_seed,
        0,
        FXMSS_HEIGHT,
        &pk_seed,
        tree_balanced,
        tree_depth,
    );

    let mut seckey = [0u8; SHRINCS_SECKEY_LEN];
    seckey[0..16].copy_from_slice(&sk_seed);
    seckey[16..32].copy_from_slice(&sk_prf);
    seckey[32..48].copy_from_slice(&pk_seed);
    seckey[48..64].copy_from_slice(&sl_root);
    seckey[64..66].copy_from_slice(&sf_structure);
    seckey[66..82].copy_from_slice(&sf_root);

    let sk = ShrincsSecretKey(seckey);
    let pk = sk.public_key();
    Ok((sk, pk))
}

/// Sign `message` with context `ctx` under `seckey`
///
/// Uses the stateful FXMSS path when `state_ctr` selects a usable leaf for
/// `seckey.sf_structure()`, or the stateless SLH-DSA path otherwise.
pub fn shrincs_sign(
    message: &[u8],
    ctx: &[u8],
    seckey: &ShrincsSecretKey,
    state_ctr: Option<u64>,
    opt_rand: Option<[u8; 16]>,
) -> Result<Vec<u8>, Error> {
    if ctx.len() > 255 {
        return Err(Error::Shrincs("SHRINCS context exceeds 255 bytes"));
    }

    let sk_seed = slice16(&seckey.0[0..16]);
    let sk_prf = slice16(&seckey.0[16..32]);
    let pk_seed = slice16(&seckey.0[32..48]);
    let sl_root = slice16(&seckey.0[48..64]);
    let sf_structure = [seckey.0[64], seckey.0[65]];
    let sf_root = slice16(&seckey.0[66..82]);

    let (tree_balanced, tree_depth) = validate_sf_structure(sf_structure)?;

    let Some((leaf_index, leaf_height)) = shrincs_sf_leaf_select(sf_structure, state_ctr) else {
        let mut bound = Vec::with_capacity(16 + message.len());
        bound.extend_from_slice(&sf_root);
        bound.extend_from_slice(message);
        let sl_sig = slh_dsa_sign(&bound, ctx, &sk_seed, &sk_prf, &pk_seed, &sl_root, opt_rand);
        let mut out = Vec::with_capacity(SHRINCS_SL_SIGNATURE_SIZE);
        out.push(FXMSS_HEIGHT);
        out.extend_from_slice(&sl_sig);
        return Ok(out);
    };

    let mut bound_message = Vec::with_capacity(2 + ctx.len() + 16 + message.len());
    bound_message.push(0);
    bound_message.push(ctx.len() as u8);
    bound_message.extend_from_slice(ctx);
    bound_message.extend_from_slice(&sl_root);
    bound_message.extend_from_slice(message);

    let r = prf_msg_sf(&sk_prf, &pk_seed, leaf_height, leaf_index, &bound_message);
    let message_digest = h_msg_sf(
        &r,
        &pk_seed,
        &sf_root,
        leaf_height,
        leaf_index,
        &bound_message,
    );
    let fxmss_sig = fxmss_sign(
        &message_digest,
        &sk_seed,
        leaf_index,
        leaf_height,
        &pk_seed,
        tree_balanced,
        tree_depth,
    )?;

    let leaf_depth = usize::from(FXMSS_HEIGHT - leaf_height);
    let leaf_index_size = leaf_depth.min(FXMSS_INDEX_BITS).div_ceil(8);
    let leaf_index_be = leaf_index.to_be_bytes();
    let leaf_index_bytes = &leaf_index_be[8 - leaf_index_size..];

    let mut out = Vec::with_capacity(1 + 16 + leaf_index_size + fxmss_sig.len());
    out.push(leaf_height);
    out.extend_from_slice(&r);
    out.extend_from_slice(leaf_index_bytes);
    out.extend_from_slice(&fxmss_sig);
    Ok(out)
}

/// Verify a SHRINCS `signature` on `message` with context `ctx` under `pubkey`
pub fn shrincs_verify(
    message: &[u8],
    signature: &[u8],
    ctx: &[u8],
    pubkey: &ShrincsPublicKey,
) -> bool {
    if ctx.len() > 255 || signature.is_empty() {
        return false;
    }

    let pk_seed = slice16(&pubkey.0[0..16]);
    let sl_root = slice16(&pubkey.0[16..32]);
    let sf_root = slice16(&pubkey.0[32..48]);

    let indicator = signature[0];
    if indicator == FXMSS_HEIGHT {
        let mut bound = Vec::with_capacity(16 + message.len());
        bound.extend_from_slice(&sf_root);
        bound.extend_from_slice(message);
        return slh_dsa_verify(&bound, &signature[1..], ctx, &pk_seed, &sl_root);
    }

    if !(SHRINCS_SF_SIGNATURE_SIZE_MIN..=SHRINCS_SF_SIGNATURE_SIZE_MAX).contains(&signature.len()) {
        return false;
    }

    let r = slice16(&signature[1..17]);
    let leaf_height = indicator;
    let leaf_depth = usize::from(FXMSS_HEIGHT - leaf_height);
    let leaf_index_size = leaf_depth.min(FXMSS_INDEX_BITS).div_ceil(8);

    if signature.len() < 17 + leaf_index_size {
        return false;
    }

    let leaf_index = be_bytes_to_u64(&signature[17..17 + leaf_index_size]);
    if leaf_depth < FXMSS_INDEX_BITS && leaf_index >= (1u64 << leaf_depth) {
        return false;
    }

    let fxmss_sig = &signature[17 + leaf_index_size..];
    if fxmss_sig.len() != 2 + WOTS_C_CHAINS_SIZE + leaf_depth * 16 {
        return false;
    }

    let mut bound_message = Vec::with_capacity(2 + ctx.len() + 16 + message.len());
    bound_message.push(0);
    bound_message.push(ctx.len() as u8);
    bound_message.extend_from_slice(ctx);
    bound_message.extend_from_slice(&sl_root);
    bound_message.extend_from_slice(message);

    let message_digest = h_msg_sf(
        &r,
        &pk_seed,
        &sf_root,
        leaf_height,
        leaf_index,
        &bound_message,
    );
    match fxmss_pubkey_from_sig(
        leaf_index,
        leaf_height,
        fxmss_sig,
        &message_digest,
        &pk_seed,
    ) {
        Some(root) => root == sf_root,
        None => false,
    }
}

fn validate_sf_structure(sf_structure: [u8; 2]) -> Result<(bool, u8), Error> {
    let [tree_shape, tree_depth] = sf_structure;
    let tree_balanced = match tree_shape {
        FXMSS_SHAPE_UNBALANCED => false,
        FXMSS_SHAPE_BALANCED => true,
        _ => return Err(Error::Shrincs("invalid FXMSS tree shape")),
    };
    if tree_balanced && tree_depth > BXMSS_MAX_DEPTH {
        return Err(Error::Shrincs("balanced FXMSS depth exceeds 64"));
    }
    Ok((tree_balanced, tree_depth))
}

fn shrincs_sf_leaf_select(sf_structure: [u8; 2], state_ctr: Option<u64>) -> Option<(u64, u8)> {
    let state_ctr = state_ctr?;
    let [tree_shape, tree_depth] = sf_structure;
    if tree_depth == 0 {
        return None;
    }
    match tree_shape {
        FXMSS_SHAPE_UNBALANCED => {
            let depth = u64::from(tree_depth);
            if state_ctr == depth {
                Some((0, FXMSS_HEIGHT - tree_depth))
            } else if state_ctr < depth {
                Some((1, FXMSS_HEIGHT - 1 - (state_ctr as u8)))
            } else {
                None
            }
        }
        FXMSS_SHAPE_BALANCED => {
            if usize::from(tree_depth) >= FXMSS_INDEX_BITS || state_ctr < (1u64 << tree_depth) {
                Some((state_ctr, FXMSS_HEIGHT - tree_depth))
            } else {
                None
            }
        }
        _ => None,
    }
}

// --- Helpers & Addresses ---

#[inline]
fn slice16(slice: &[u8]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out.copy_from_slice(slice);
    out
}

#[inline]
fn be_bytes_to_u64(bytes: &[u8]) -> u64 {
    let mut val = 0u64;
    for &b in bytes {
        val = (val << 8) | u64::from(b);
    }
    val
}

#[inline]
fn pack_adrs(height: u8, index: u64, adrs_type: u8, w1: u32, w2: u32, w3: u32) -> [u8; 22] {
    let mut out = [0u8; 22];
    out[0] = height;
    out[1..9].copy_from_slice(&index.to_be_bytes());
    out[9] = adrs_type;
    out[10..14].copy_from_slice(&w1.to_be_bytes());
    out[14..18].copy_from_slice(&w2.to_be_bytes());
    out[18..22].copy_from_slice(&w3.to_be_bytes());
    out
}

fn base_2b(x: &[u8], b: usize, out_len: usize) -> Vec<usize> {
    let mut out = vec![0usize; out_len];
    let mut j = 0usize;
    let mut bits = 0usize;
    let mut total = 0u64;
    for slot in &mut out {
        let need = b.saturating_sub(bits).div_ceil(8);
        for _ in 0..need {
            let byte = if j < x.len() { x[j] } else { 0 };
            total = (total << 8) + u64::from(byte);
            j += 1;
            bits += 8;
        }
        bits -= b;
        *slot = (total >> bits) as usize;
        total &= (1u64 << bits) - 1;
    }
    out
}

// --- Tweaked Hash Functions ---

#[inline]
fn tweaked_hash(pk_seed: &[u8; 16], adrs: &[u8; 22], body: &[u8]) -> [u8; 16] {
    let mut engine = sha256::Hash::engine();
    engine.input(pk_seed);
    engine.input(&ZERO_48);
    engine.input(adrs);
    engine.input(body);
    let digest = sha256::Hash::from_engine(engine).to_byte_array();
    slice16(&digest[..16])
}

#[inline]
fn tweaked_hash_pair(
    pk_seed: &[u8; 16],
    adrs: &[u8; 22],
    left: &[u8; 16],
    right: &[u8; 16],
) -> [u8; 16] {
    let mut engine = sha256::Hash::engine();
    engine.input(pk_seed);
    engine.input(&ZERO_48);
    engine.input(adrs);
    engine.input(left);
    engine.input(right);
    let digest = sha256::Hash::from_engine(engine).to_byte_array();
    slice16(&digest[..16])
}

#[inline]
fn h_grind(
    pk_seed: &[u8; 16],
    node_height: u8,
    node_index: u64,
    digest: &[u8; 32],
    counter: u16,
) -> [u8; 16] {
    let mut engine = sha256::Hash::engine();
    engine.input(pk_seed);
    engine.input(&ZERO_48);
    engine.input(&[node_height]);
    engine.input(&node_index.to_be_bytes());
    engine.input(&[SF_WOTS_C_GRIND]);
    engine.input(digest);
    engine.input(&[0u8; 8]);
    engine.input(&counter.to_be_bytes());
    let out = sha256::Hash::from_engine(engine).to_byte_array();
    slice16(&out[..16])
}

fn h_msg_sl(r: &[u8; 16], pk_seed: &[u8; 16], sl_root: &[u8; 16], message: &[u8]) -> [u8; 32] {
    let mut inner = sha256::Hash::engine();
    inner.input(r);
    inner.input(pk_seed);
    inner.input(sl_root);
    inner.input(message);
    let inner_hash = sha256::Hash::from_engine(inner).to_byte_array();

    let mut outer = sha256::Hash::engine();
    outer.input(r);
    outer.input(pk_seed);
    outer.input(&inner_hash);
    outer.input(&[0u8; 4]);
    sha256::Hash::from_engine(outer).to_byte_array()
}

fn h_msg_sf(
    r: &[u8; 16],
    pk_seed: &[u8; 16],
    sf_root: &[u8; 16],
    leaf_height: u8,
    leaf_index: u64,
    message: &[u8],
) -> [u8; 32] {
    let mut leaf = [0u8; 9];
    leaf[0] = leaf_height;
    leaf[1..9].copy_from_slice(&leaf_index.to_be_bytes());

    let mut inner = sha256::Hash::engine();
    inner.input(r);
    inner.input(pk_seed);
    inner.input(sf_root);
    inner.input(&leaf);
    inner.input(message);
    let inner_hash = sha256::Hash::from_engine(inner).to_byte_array();

    let mut outer = sha256::Hash::engine();
    outer.input(r);
    outer.input(pk_seed);
    outer.input(&inner_hash);
    outer.input(&leaf);
    sha256::Hash::from_engine(outer).to_byte_array()
}

fn prf_msg_sl(sk_prf: &[u8; 16], opt_rand: &[u8; 16], message: &[u8]) -> [u8; 16] {
    let mut engine = HmacEngine::<sha256::Hash>::new(sk_prf);
    engine.input(opt_rand);
    engine.input(message);
    let out = hmac::Hmac::<sha256::Hash>::from_engine(engine).to_byte_array();
    slice16(&out[..16])
}

fn prf_msg_sf(
    sk_prf: &[u8; 16],
    pk_seed: &[u8; 16],
    leaf_height: u8,
    leaf_index: u64,
    message: &[u8],
) -> [u8; 16] {
    let mut key = [0xFFu8; 64];
    key[0..16].copy_from_slice(sk_prf);
    let mut engine = HmacEngine::<sha256::Hash>::new(&key);
    engine.input(pk_seed);
    engine.input(&[leaf_height]);
    engine.input(&leaf_index.to_be_bytes());
    engine.input(message);
    let out = hmac::Hmac::<sha256::Hash>::from_engine(engine).to_byte_array();
    slice16(&out[..16])
}

// --- Winternitz (WOTS-TW & WOTS+C) ---

#[allow(clippy::too_many_arguments)]
fn wots_tw_chain_iter(
    mut node: [u8; 16],
    start: u32,
    stop: u32,
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
    keypair_index: u32,
    chain_index: u32,
) -> [u8; 16] {
    for j in start..stop {
        let adrs = pack_adrs(
            layer,
            tree_address,
            SL_WOTS_TW_HASH,
            keypair_index,
            chain_index,
            j,
        );
        node = tweaked_hash(pk_seed, &adrs, &node);
    }
    node
}

fn wots_c_chain_iter(
    mut node: [u8; 16],
    start: u32,
    stop: u32,
    pk_seed: &[u8; 16],
    node_height: u8,
    node_index: u64,
    chain_index: u32,
) -> [u8; 16] {
    for j in start..stop {
        let adrs = pack_adrs(node_height, node_index, SF_WOTS_C_HASH, 0, chain_index, j);
        node = tweaked_hash(pk_seed, &adrs, &node);
    }
    node
}

fn wots_tw_message_to_indexes(message: &[u8; 16]) -> [usize; WOTS_TW_CHAIN_COUNT] {
    let msg_indexes = base_2b(message, WOTS_TW_CHAIN_BITS, WOTS_TW_CHAIN_COUNT1);
    let sum: usize = msg_indexes.iter().sum();
    let checksum = WOTS_TW_CHECKSUM_MAX - sum;

    let mut out = [0usize; WOTS_TW_CHAIN_COUNT];
    out[..WOTS_TW_CHAIN_COUNT1].copy_from_slice(&msg_indexes);
    for i in 0..WOTS_TW_CHAIN_COUNT2 {
        out[WOTS_TW_CHAIN_COUNT1 + WOTS_TW_CHAIN_COUNT2 - 1 - i] =
            (checksum >> (WOTS_TW_CHAIN_BITS * i)) & ((1 << WOTS_TW_CHAIN_BITS) - 1);
    }
    out
}

fn wots_tw_pubkey_gen(
    sk_seed: &[u8; 16],
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
    keypair_index: u32,
) -> [u8; 16] {
    let mut tips = [0u8; WOTS_TW_CHAINS_SIZE];
    let stop = (1u32 << WOTS_TW_CHAIN_BITS) - 1;
    for i in 0..WOTS_TW_CHAIN_COUNT {
        let prf_adrs = pack_adrs(
            layer,
            tree_address,
            SL_WOTS_TW_PRF,
            keypair_index,
            i as u32,
            0,
        );
        let sk = tweaked_hash(pk_seed, &prf_adrs, sk_seed);
        let tip = wots_tw_chain_iter(
            sk,
            0,
            stop,
            pk_seed,
            layer,
            tree_address,
            keypair_index,
            i as u32,
        );
        tips[i * 16..(i + 1) * 16].copy_from_slice(&tip);
    }
    let pk_adrs = pack_adrs(layer, tree_address, SL_WOTS_TW_PK, keypair_index, 0, 0);
    tweaked_hash(pk_seed, &pk_adrs, &tips)
}

fn wots_tw_sign(
    message: &[u8; 16],
    sk_seed: &[u8; 16],
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
    keypair_index: u32,
) -> [u8; WOTS_TW_CHAINS_SIZE] {
    let indexes = wots_tw_message_to_indexes(message);
    let mut sig = [0u8; WOTS_TW_CHAINS_SIZE];
    for (i, &idx) in indexes.iter().enumerate() {
        let prf_adrs = pack_adrs(
            layer,
            tree_address,
            SL_WOTS_TW_PRF,
            keypair_index,
            i as u32,
            0,
        );
        let sk = tweaked_hash(pk_seed, &prf_adrs, sk_seed);
        let part = wots_tw_chain_iter(
            sk,
            0,
            idx as u32,
            pk_seed,
            layer,
            tree_address,
            keypair_index,
            i as u32,
        );
        sig[i * 16..(i + 1) * 16].copy_from_slice(&part);
    }
    sig
}

fn wots_tw_pubkey_from_sig(
    signature: &[u8],
    message: &[u8; 16],
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
    keypair_index: u32,
) -> [u8; 16] {
    let indexes = wots_tw_message_to_indexes(message);
    let mut tips = [0u8; WOTS_TW_CHAINS_SIZE];
    let stop = (1u32 << WOTS_TW_CHAIN_BITS) - 1;
    for (i, &idx) in indexes.iter().enumerate() {
        let node = slice16(&signature[i * 16..(i + 1) * 16]);
        let tip = wots_tw_chain_iter(
            node,
            idx as u32,
            stop,
            pk_seed,
            layer,
            tree_address,
            keypair_index,
            i as u32,
        );
        tips[i * 16..(i + 1) * 16].copy_from_slice(&tip);
    }
    let pk_adrs = pack_adrs(layer, tree_address, SL_WOTS_TW_PK, keypair_index, 0, 0);
    tweaked_hash(pk_seed, &pk_adrs, &tips)
}

fn wots_c_grind_to_constant_sum(
    pk_seed: &[u8; 16],
    message_digest: &[u8; 32],
    node_height: u8,
    node_index: u64,
) -> Result<(u16, Vec<usize>), Error> {
    for counter in 0..=u16::MAX {
        let hashed = h_grind(pk_seed, node_height, node_index, message_digest, counter);
        let indexes = base_2b(&hashed, WOTS_C_CHAIN_BITS, WOTS_C_CHAIN_COUNT);
        if indexes.iter().sum::<usize>() == WOTS_C_CONSTANT_SUM {
            return Ok((counter, indexes));
        }
    }
    Err(Error::Shrincs("WOTS+C grind exhausted"))
}

fn wots_c_map_digest(
    pk_seed: &[u8; 16],
    message_digest: &[u8; 32],
    node_height: u8,
    node_index: u64,
    counter: u16,
) -> Option<Vec<usize>> {
    let hashed = h_grind(pk_seed, node_height, node_index, message_digest, counter);
    let indexes = base_2b(&hashed, WOTS_C_CHAIN_BITS, WOTS_C_CHAIN_COUNT);
    (indexes.iter().sum::<usize>() == WOTS_C_CONSTANT_SUM).then_some(indexes)
}

fn wots_c_pubkey_gen(
    sk_seed: &[u8; 16],
    pk_seed: &[u8; 16],
    node_height: u8,
    node_index: u64,
    tree_balanced: bool,
    tree_depth: u8,
) -> [u8; 16] {
    let mut tips = [0u8; WOTS_C_CHAINS_SIZE];
    let stop = (1u32 << WOTS_C_CHAIN_BITS) - 1;
    let w1 = (u32::from(tree_balanced) << 24) | (u32::from(tree_depth) << 16);
    for i in 0..WOTS_C_CHAIN_COUNT {
        let prf_adrs = pack_adrs(node_height, node_index, SF_WOTS_C_PRF, w1, i as u32, 0);
        let sk = tweaked_hash(pk_seed, &prf_adrs, sk_seed);
        let tip = wots_c_chain_iter(sk, 0, stop, pk_seed, node_height, node_index, i as u32);
        tips[i * 16..(i + 1) * 16].copy_from_slice(&tip);
    }
    let pk_adrs = pack_adrs(node_height, node_index, SF_WOTS_C_PK, 0, 0, 0);
    tweaked_hash(pk_seed, &pk_adrs, &tips)
}

fn wots_c_sign(
    message_digest: &[u8; 32],
    sk_seed: &[u8; 16],
    pk_seed: &[u8; 16],
    node_height: u8,
    node_index: u64,
    tree_balanced: bool,
    tree_depth: u8,
) -> Result<[u8; 2 + WOTS_C_CHAINS_SIZE], Error> {
    let (counter, indexes) =
        wots_c_grind_to_constant_sum(pk_seed, message_digest, node_height, node_index)?;
    let mut sig = [0u8; 2 + WOTS_C_CHAINS_SIZE];
    sig[0..2].copy_from_slice(&counter.to_be_bytes());
    let w1 = (u32::from(tree_balanced) << 24) | (u32::from(tree_depth) << 16);
    for (i, &idx) in indexes.iter().enumerate() {
        let prf_adrs = pack_adrs(node_height, node_index, SF_WOTS_C_PRF, w1, i as u32, 0);
        let sk = tweaked_hash(pk_seed, &prf_adrs, sk_seed);
        let part = wots_c_chain_iter(
            sk,
            0,
            idx as u32,
            pk_seed,
            node_height,
            node_index,
            i as u32,
        );
        sig[2 + i * 16..2 + (i + 1) * 16].copy_from_slice(&part);
    }
    Ok(sig)
}

fn wots_c_pubkey_from_sig(
    signature: &[u8],
    message_digest: &[u8; 32],
    pk_seed: &[u8; 16],
    node_height: u8,
    node_index: u64,
) -> Option<[u8; 16]> {
    let counter = u16::from_be_bytes([signature[0], signature[1]]);
    let indexes = wots_c_map_digest(pk_seed, message_digest, node_height, node_index, counter)?;
    let mut tips = [0u8; WOTS_C_CHAINS_SIZE];
    let stop = (1u32 << WOTS_C_CHAIN_BITS) - 1;
    for (i, &idx) in indexes.iter().enumerate() {
        let node = slice16(&signature[2 + i * 16..2 + (i + 1) * 16]);
        let tip = wots_c_chain_iter(
            node,
            idx as u32,
            stop,
            pk_seed,
            node_height,
            node_index,
            i as u32,
        );
        tips[i * 16..(i + 1) * 16].copy_from_slice(&tip);
    }
    let pk_adrs = pack_adrs(node_height, node_index, SF_WOTS_C_PK, 0, 0, 0);
    Some(tweaked_hash(pk_seed, &pk_adrs, &tips))
}

// --- XMSS & Hypertree ---

fn xmss_node(
    sk_seed: &[u8; 16],
    node_index: u32,
    node_height: u32,
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
) -> [u8; 16] {
    if node_height == 0 {
        return wots_tw_pubkey_gen(sk_seed, pk_seed, layer, tree_address, node_index);
    }
    let lchild = xmss_node(
        sk_seed,
        node_index << 1,
        node_height - 1,
        pk_seed,
        layer,
        tree_address,
    );
    let rchild = xmss_node(
        sk_seed,
        (node_index << 1) + 1,
        node_height - 1,
        pk_seed,
        layer,
        tree_address,
    );
    let parent = pack_adrs(
        layer,
        tree_address,
        SL_XMSS_TREE,
        0,
        node_height,
        node_index,
    );
    tweaked_hash_pair(pk_seed, &parent, &lchild, &rchild)
}

fn xmss_sign(
    message: &[u8; 16],
    sk_seed: &[u8; 16],
    keypair_index: u32,
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
) -> [u8; SPHX_XMSS_SIGNATURE_SIZE] {
    let mut sig = [0u8; SPHX_XMSS_SIGNATURE_SIZE];
    let wots_sig = wots_tw_sign(
        message,
        sk_seed,
        pk_seed,
        layer,
        tree_address,
        keypair_index,
    );
    sig[..WOTS_TW_CHAINS_SIZE].copy_from_slice(&wots_sig);
    for j in 0..SPHX_XMSS_HEIGHT {
        let sibling_index = (keypair_index >> j) ^ 1;
        let sib = xmss_node(
            sk_seed,
            sibling_index,
            j as u32,
            pk_seed,
            layer,
            tree_address,
        );
        let offset = WOTS_TW_CHAINS_SIZE + j * 16;
        sig[offset..offset + 16].copy_from_slice(&sib);
    }
    sig
}

fn xmss_pubkey_from_sig(
    keypair_index: u32,
    signature: &[u8],
    message: &[u8; 16],
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
) -> [u8; 16] {
    let wots_sig = &signature[..WOTS_TW_CHAINS_SIZE];
    let xmss_auth = &signature[WOTS_TW_CHAINS_SIZE..SPHX_XMSS_SIGNATURE_SIZE];
    let mut node = wots_tw_pubkey_from_sig(
        wots_sig,
        message,
        pk_seed,
        layer,
        tree_address,
        keypair_index,
    );
    for k in 0..SPHX_XMSS_HEIGHT {
        let parent = pack_adrs(
            layer,
            tree_address,
            SL_XMSS_TREE,
            0,
            (k + 1) as u32,
            keypair_index >> (k + 1),
        );
        let sibling = slice16(&xmss_auth[k * 16..(k + 1) * 16]);
        if ((keypair_index >> k) & 1) == 1 {
            node = tweaked_hash_pair(pk_seed, &parent, &sibling, &node);
        } else {
            node = tweaked_hash_pair(pk_seed, &parent, &node, &sibling);
        }
    }
    node
}

fn hypertree_sign(
    mut message: [u8; 16],
    sk_seed: &[u8; 16],
    pk_seed: &[u8; 16],
    mut tree_index: u64,
    mut leaf_index: u32,
) -> Vec<u8> {
    let mut sig = Vec::with_capacity(HYPERTREE_SIGNATURE_SIZE);
    for j in 0..SPHX_LAYER_COUNT {
        let layer_sig = xmss_sign(&message, sk_seed, leaf_index, pk_seed, j as u8, tree_index);
        message = xmss_pubkey_from_sig(
            leaf_index, &layer_sig, &message, pk_seed, j as u8, tree_index,
        );
        leaf_index = (tree_index & ((1u64 << SPHX_XMSS_HEIGHT) - 1)) as u32;
        tree_index >>= SPHX_XMSS_HEIGHT;
        sig.extend_from_slice(&layer_sig);
    }
    sig
}

fn hypertree_verify(
    mut message: [u8; 16],
    signature: &[u8],
    pk_seed: &[u8; 16],
    mut tree_index: u64,
    mut leaf_index: u32,
    sl_root: &[u8; 16],
) -> bool {
    for j in 0..SPHX_LAYER_COUNT {
        let layer_sig =
            &signature[j * SPHX_XMSS_SIGNATURE_SIZE..(j + 1) * SPHX_XMSS_SIGNATURE_SIZE];
        message = xmss_pubkey_from_sig(
            leaf_index, layer_sig, &message, pk_seed, j as u8, tree_index,
        );
        leaf_index = (tree_index & ((1u64 << SPHX_XMSS_HEIGHT) - 1)) as u32;
        tree_index >>= SPHX_XMSS_HEIGHT;
    }
    &message == sl_root
}

// --- FXMSS ---

fn fxmss_node(
    sk_seed: &[u8; 16],
    node_index: u64,
    node_height: u8,
    pk_seed: &[u8; 16],
    tree_balanced: bool,
    tree_depth: u8,
) -> [u8; 16] {
    let node_depth = FXMSS_HEIGHT - node_height;
    if node_depth == tree_depth || (!tree_balanced && node_index == 1) {
        return wots_c_pubkey_gen(
            sk_seed,
            pk_seed,
            node_height,
            node_index,
            tree_balanced,
            tree_depth,
        );
    }
    let lchild = fxmss_node(
        sk_seed,
        node_index << 1,
        node_height - 1,
        pk_seed,
        tree_balanced,
        tree_depth,
    );
    let rchild = fxmss_node(
        sk_seed,
        (node_index << 1) + 1,
        node_height - 1,
        pk_seed,
        tree_balanced,
        tree_depth,
    );
    let parent = pack_adrs(node_height, node_index, SF_FXMSS_TREE, 0, 0, 0);
    tweaked_hash_pair(pk_seed, &parent, &lchild, &rchild)
}

fn fxmss_sign(
    message_digest: &[u8; 32],
    sk_seed: &[u8; 16],
    leaf_index: u64,
    leaf_height: u8,
    pk_seed: &[u8; 16],
    tree_balanced: bool,
    tree_depth: u8,
) -> Result<Vec<u8>, Error> {
    let leaf_depth = usize::from(FXMSS_HEIGHT - leaf_height);
    let wots_sig = wots_c_sign(
        message_digest,
        sk_seed,
        pk_seed,
        leaf_height,
        leaf_index,
        tree_balanced,
        tree_depth,
    )?;
    let mut sig = Vec::with_capacity(wots_sig.len() + leaf_depth * 16);
    sig.extend_from_slice(&wots_sig);
    for level in 0..leaf_depth {
        let sibling_index = (leaf_index >> level) ^ 1;
        let sibling_height = leaf_height + (level as u8);
        let sib = fxmss_node(
            sk_seed,
            sibling_index,
            sibling_height,
            pk_seed,
            tree_balanced,
            tree_depth,
        );
        sig.extend_from_slice(&sib);
    }
    Ok(sig)
}

fn fxmss_pubkey_from_sig(
    leaf_index: u64,
    leaf_height: u8,
    signature: &[u8],
    message_digest: &[u8; 32],
    pk_seed: &[u8; 16],
) -> Option<[u8; 16]> {
    let wots_sig = &signature[..2 + WOTS_C_CHAINS_SIZE];
    let xmss_auth = &signature[2 + WOTS_C_CHAINS_SIZE..];
    let leaf_depth = usize::from(FXMSS_HEIGHT - leaf_height);
    if xmss_auth.len() != leaf_depth * 16 {
        return None;
    }

    let mut node =
        wots_c_pubkey_from_sig(wots_sig, message_digest, pk_seed, leaf_height, leaf_index)?;
    for level in 0..leaf_depth {
        let ancestor_index = leaf_index >> level;
        let parent = pack_adrs(
            leaf_height + (level as u8) + 1,
            ancestor_index >> 1,
            SF_FXMSS_TREE,
            0,
            0,
            0,
        );
        let sibling = slice16(&xmss_auth[level * 16..(level + 1) * 16]);
        if (ancestor_index & 1) == 0 {
            node = tweaked_hash_pair(pk_seed, &parent, &node, &sibling);
        } else {
            node = tweaked_hash_pair(pk_seed, &parent, &sibling, &node);
        }
    }
    Some(node)
}

// --- FORS ---

fn fors_sk_gen(
    sk_seed: &[u8; 16],
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
    keypair_index: u32,
    node_index: u32,
) -> [u8; 16] {
    let adrs = pack_adrs(
        layer,
        tree_address,
        SL_FORS_PRF,
        keypair_index,
        0,
        node_index,
    );
    tweaked_hash(pk_seed, &adrs, sk_seed)
}

fn fors_node(
    sk_seed: &[u8; 16],
    node_index: u32,
    node_height: u32,
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
    keypair_index: u32,
) -> [u8; 16] {
    if node_height == 0 {
        let preimage = fors_sk_gen(
            sk_seed,
            pk_seed,
            layer,
            tree_address,
            keypair_index,
            node_index,
        );
        let leaf = pack_adrs(
            layer,
            tree_address,
            SL_FORS_TREE,
            keypair_index,
            0,
            node_index,
        );
        return tweaked_hash(pk_seed, &leaf, &preimage);
    }
    let lchild = fors_node(
        sk_seed,
        node_index << 1,
        node_height - 1,
        pk_seed,
        layer,
        tree_address,
        keypair_index,
    );
    let rchild = fors_node(
        sk_seed,
        (node_index << 1) + 1,
        node_height - 1,
        pk_seed,
        layer,
        tree_address,
        keypair_index,
    );
    let parent = pack_adrs(
        layer,
        tree_address,
        SL_FORS_TREE,
        keypair_index,
        node_height,
        node_index,
    );
    tweaked_hash_pair(pk_seed, &parent, &lchild, &rchild)
}

fn fors_sign(
    message_digest: &[u8],
    sk_seed: &[u8; 16],
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
    keypair_index: u32,
) -> Vec<u8> {
    let mut sig = Vec::with_capacity(FORS_SIGNATURE_SIZE);
    let index_set = base_2b(message_digest, SPHX_FORS_HEIGHT, SPHX_FORS_COUNT);
    for (i, &idx) in index_set.iter().enumerate() {
        let tree_index = ((i << SPHX_FORS_HEIGHT) + idx) as u32;
        let preimage = fors_sk_gen(
            sk_seed,
            pk_seed,
            layer,
            tree_address,
            keypair_index,
            tree_index,
        );
        sig.extend_from_slice(&preimage);
        for j in 0..SPHX_FORS_HEIGHT {
            let sibling_index = (tree_index >> j) ^ 1;
            let sib = fors_node(
                sk_seed,
                sibling_index,
                j as u32,
                pk_seed,
                layer,
                tree_address,
                keypair_index,
            );
            sig.extend_from_slice(&sib);
        }
    }
    sig
}

fn fors_pubkey_from_sig(
    signature: &[u8],
    message_digest: &[u8],
    pk_seed: &[u8; 16],
    layer: u8,
    tree_address: u64,
    keypair_index: u32,
) -> [u8; 16] {
    let index_set = base_2b(message_digest, SPHX_FORS_HEIGHT, SPHX_FORS_COUNT);
    let mut roots = [0u8; SPHX_FORS_COUNT * 16];
    for (i, &idx) in index_set.iter().enumerate() {
        let sig_offset = i * 16 * (SPHX_FORS_HEIGHT + 1);
        let preimage = slice16(&signature[sig_offset..sig_offset + 16]);
        let tree_index = ((i << SPHX_FORS_HEIGHT) + idx) as u32;

        let leaf = pack_adrs(
            layer,
            tree_address,
            SL_FORS_TREE,
            keypair_index,
            0,
            tree_index,
        );
        let mut node = tweaked_hash(pk_seed, &leaf, &preimage);
        for j in 0..SPHX_FORS_HEIGHT {
            let parent = pack_adrs(
                layer,
                tree_address,
                SL_FORS_TREE,
                keypair_index,
                (j + 1) as u32,
                tree_index >> (j + 1),
            );
            let sib_offset = sig_offset + 16 * (j + 1);
            let sibling = slice16(&signature[sib_offset..sib_offset + 16]);
            if ((tree_index >> j) & 1) == 1 {
                node = tweaked_hash_pair(pk_seed, &parent, &sibling, &node);
            } else {
                node = tweaked_hash_pair(pk_seed, &parent, &node, &sibling);
            }
        }
        roots[i * 16..(i + 1) * 16].copy_from_slice(&node);
    }
    let adrs = pack_adrs(layer, tree_address, SL_FORS_ROOTS, keypair_index, 0, 0);
    tweaked_hash(pk_seed, &adrs, &roots)
}

// --- SLH-DSA ---

fn slh_dsa_digest_message(
    r: &[u8; 16],
    pk_seed: &[u8; 16],
    sl_root: &[u8; 16],
    message: &[u8],
) -> ([u8; FORS_DIGEST_SIZE], u64, u32) {
    let digest = h_msg_sl(r, pk_seed, sl_root, message);
    let mut fors_digest = [0u8; FORS_DIGEST_SIZE];
    fors_digest.copy_from_slice(&digest[..FORS_DIGEST_SIZE]);

    let tree_index_digest =
        &digest[FORS_DIGEST_SIZE..FORS_DIGEST_SIZE + SPHX_DIGEST_TREE_INDEX_SIZE];
    let leaf_index_digest =
        &digest[FORS_DIGEST_SIZE + SPHX_DIGEST_TREE_INDEX_SIZE..SPHX_DIGEST_PREFIX_SIZE];

    let tree_index = be_bytes_to_u64(tree_index_digest) & ((1u64 << SPHX_TREE_INDEX_BITS) - 1);
    let leaf_index = (be_bytes_to_u64(leaf_index_digest) & ((1u64 << SPHX_XMSS_HEIGHT) - 1)) as u32;
    (fors_digest, tree_index, leaf_index)
}

fn slh_dsa_sign(
    message: &[u8],
    ctx: &[u8],
    sk_seed: &[u8; 16],
    sk_prf: &[u8; 16],
    pk_seed: &[u8; 16],
    sl_root: &[u8; 16],
    opt_rand: Option<[u8; 16]>,
) -> Vec<u8> {
    let mut contextualized_msg = Vec::with_capacity(2 + ctx.len() + message.len());
    contextualized_msg.push(0);
    contextualized_msg.push(ctx.len() as u8);
    contextualized_msg.extend_from_slice(ctx);
    contextualized_msg.extend_from_slice(message);

    let opt_rand = opt_rand.unwrap_or(*pk_seed);
    let r = prf_msg_sl(sk_prf, &opt_rand, &contextualized_msg);
    let (fors_digest, tree_index, leaf_index) =
        slh_dsa_digest_message(&r, pk_seed, sl_root, &contextualized_msg);

    let fors_signature = fors_sign(&fors_digest, sk_seed, pk_seed, 0, tree_index, leaf_index);
    let fors_pubkey = fors_pubkey_from_sig(
        &fors_signature,
        &fors_digest,
        pk_seed,
        0,
        tree_index,
        leaf_index,
    );
    let hypertree_signature = hypertree_sign(fors_pubkey, sk_seed, pk_seed, tree_index, leaf_index);

    let mut out = Vec::with_capacity(SPHX_SIGNATURE_SIZE);
    out.extend_from_slice(&r);
    out.extend_from_slice(&fors_signature);
    out.extend_from_slice(&hypertree_signature);
    out
}

fn slh_dsa_verify(
    message: &[u8],
    signature: &[u8],
    ctx: &[u8],
    pk_seed: &[u8; 16],
    sl_root: &[u8; 16],
) -> bool {
    if signature.len() != SPHX_SIGNATURE_SIZE {
        return false;
    }
    let mut contextualized_msg = Vec::with_capacity(2 + ctx.len() + message.len());
    contextualized_msg.push(0);
    contextualized_msg.push(ctx.len() as u8);
    contextualized_msg.extend_from_slice(ctx);
    contextualized_msg.extend_from_slice(message);

    let r = slice16(&signature[0..16]);
    let fors_signature = &signature[16..16 + FORS_SIGNATURE_SIZE];
    let hypertree_signature = &signature[16 + FORS_SIGNATURE_SIZE..SPHX_SIGNATURE_SIZE];

    let (fors_digest, tree_index, leaf_index) =
        slh_dsa_digest_message(&r, pk_seed, sl_root, &contextualized_msg);
    let fors_pubkey = fors_pubkey_from_sig(
        fors_signature,
        &fors_digest,
        pk_seed,
        0,
        tree_index,
        leaf_index,
    );
    hypertree_verify(
        fors_pubkey,
        hypertree_signature,
        pk_seed,
        tree_index,
        leaf_index,
        sl_root,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact cross-implementation test vector generated from
    /// `SHRINCS/shrincs-bip@ab78e53e09736576adc53a76a0e6aa0efbc8b6b7/impl/shrincs.py`
    /// using NUT-13 type `0x05` key derivation (`sf_structure = 0x00 0x1f`) and
    /// NUT-XX context `Cashu_NutrootScript`.
    #[test]
    fn shrincs_bip_reference_vectors() {
        let key_seed: [u8; 48] = hex::decode(
            "c20998a45d4fe56f4d717d3a9c0c32ae10c54bd7d5e232b0ee7f9c8f129e0e39d6b2372198e1310511c3dd4332cf078b",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let (seckey, pubkey) = shrincs_keygen(&key_seed, SHRINCS_NUT13_SF_STRUCTURE).unwrap();
        assert_eq!(
            hex::encode(seckey.as_bytes()),
            "c20998a45d4fe56f4d717d3a9c0c32ae10c54bd7d5e232b0ee7f9c8f129e0e39d6b2372198e1310511c3dd4332cf078ba3aa1198ad06ee1bec03b0981cc16793001f448aaf3f2e2c2f794371bc0ff56ae8b1"
        );
        assert_eq!(
            pubkey.to_string(),
            "d6b2372198e1310511c3dd4332cf078ba3aa1198ad06ee1bec03b0981cc16793448aaf3f2e2c2f794371bc0ff56ae8b1"
        );

        let digest =
            hex::decode("e1d7170b89a2b6eedec90453e32b6c320dfadd590e6a6454bddec95a0e3834cd")
                .unwrap();

        // Stateful counter 0
        let sig_sf0 = seckey
            .sign_stateful(&digest, SHRINCS_SCRIPT_CTX, 0, None)
            .unwrap();
        assert_eq!(sig_sf0.len(), 548);
        assert_eq!(
            hex::encode(sha256::Hash::hash(&sig_sf0).to_byte_array()),
            "d1d79b183fb78649a6e2d6bc019cd6896aee0103ada5ee3dc07df1263f737128"
        );
        assert!(shrincs_verify(
            &digest,
            &sig_sf0,
            SHRINCS_SCRIPT_CTX,
            &pubkey
        ));

        // Stateful counter 1
        let sig_sf1 = seckey
            .sign_stateful(&digest, SHRINCS_SCRIPT_CTX, 1, None)
            .unwrap();
        assert_eq!(sig_sf1.len(), 564);
        assert_eq!(
            hex::encode(sha256::Hash::hash(&sig_sf1).to_byte_array()),
            "fd15d71ddb4f553cdf39718b244841db4e7a6024717f82a93c6ae93a949005a9"
        );
        assert!(shrincs_verify(
            &digest,
            &sig_sf1,
            SHRINCS_SCRIPT_CTX,
            &pubkey
        ));

        // Stateless deterministic
        let sig_sl = seckey
            .sign_stateless(&digest, SHRINCS_SCRIPT_CTX, None)
            .unwrap();
        assert_eq!(sig_sl.len(), SHRINCS_SL_SIGNATURE_SIZE);
        assert_eq!(
            hex::encode(sha256::Hash::hash(&sig_sl).to_byte_array()),
            "9a170364075b9b3b4dbd31459916efa5c83b584790195944d646e1f068654b35"
        );
        assert!(shrincs_verify(
            &digest,
            &sig_sl,
            SHRINCS_SCRIPT_CTX,
            &pubkey
        ));

        // Wrong context or tampered signature/message must fail
        assert!(!shrincs_verify(&digest, &sig_sf0, b"WrongCtx", &pubkey));
        assert!(!shrincs_verify(&digest, &sig_sl, b"WrongCtx", &pubkey));
        let mut bad_digest = digest.clone();
        bad_digest[0] ^= 0x01;
        assert!(!shrincs_verify(
            &bad_digest,
            &sig_sf0,
            SHRINCS_SCRIPT_CTX,
            &pubkey
        ));
        let mut bad_sig = sig_sf0.clone();
        bad_sig[20] ^= 0x01;
        assert!(!shrincs_verify(
            &digest,
            &bad_sig,
            SHRINCS_SCRIPT_CTX,
            &pubkey
        ));
    }

    #[test]
    fn invalid_sf_structure_rejected() {
        let seed = [0x11u8; 48];
        assert!(shrincs_keygen(&seed, [0x02, 0x04]).is_err());
        assert!(shrincs_keygen(&seed, [0x01, 65]).is_err());
    }
}
