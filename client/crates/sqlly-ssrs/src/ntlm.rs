//! NTLMv2 client messages (MS-NLMSSP), for signing in to report servers from
//! any OS. NTLMv1 and LM answers are never sent.
//!
//! MD4 and MD5 are what the protocol is made of, not a choice made here. Over
//! TLS the answer is tied to the server's certificate (channel binding), so it
//! cannot be relayed to another server.

use hmac::{Hmac, KeyInit, Mac};
use md5::{Digest, Md5};

use crate::error::{Result, SsrsError};
use crate::secret::Secret;

pub const SIGNATURE: &[u8; 8] = b"NTLMSSP\0";

const UNICODE: u32 = 0x0000_0001;
const REQUEST_TARGET: u32 = 0x0000_0004;
const NTLM: u32 = 0x0000_0200;
const ALWAYS_SIGN: u32 = 0x0000_8000;
const EXTENDED_SESSION_SECURITY: u32 = 0x0008_0000;
const TARGET_INFO: u32 = 0x0080_0000;
const KEY_128: u32 = 0x2000_0000;
const KEY_56: u32 = 0x8000_0000;
/// Key exchange is left out: nothing is signed or sealed after sign-in, so no
/// session key has to travel.
const OUR_FLAGS: u32 = UNICODE
    | REQUEST_TARGET
    | NTLM
    | ALWAYS_SIGN
    | EXTENDED_SESSION_SECURITY
    | TARGET_INFO
    | KEY_128
    | KEY_56;

const AV_EOL: u16 = 0;
const AV_FLAGS: u16 = 6;
const AV_TIMESTAMP: u16 = 7;
const AV_TARGET_NAME: u16 = 9;
const AV_CHANNEL_BINDINGS: u16 = 10;
const AV_FLAG_MIC: u32 = 2;

/// Fixed part of the authenticate message, with version and MIC.
const AUTHENTICATE_HEADER: usize = 88;
const MIC_AT: usize = 72;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub domain: String,
    pub user: String,
    pub password: Secret,
}

impl Account {
    /// `DOMAIN\user`, `user@domain` or a plain local user. A user principal
    /// name goes whole into the user field, as Windows does it.
    pub fn parse(name: &str, password: Secret) -> Self {
        let (domain, user) = name.split_once('\\').unwrap_or(("", name));
        Self {
            domain: domain.trim().to_owned(),
            user: user.trim().to_owned(),
            password,
        }
    }
}

/// The parts that change every time, separate so tests can fix them.
#[derive(Debug, Clone, Copy)]
pub struct Entropy {
    pub client_challenge: [u8; 8],
    /// Windows file time; used only when the server sends none.
    pub now: u64,
}

impl Entropy {
    pub fn fresh() -> Self {
        // 100 ns steps since 1601.
        let unix = chrono::Utc::now().timestamp_micros().max(0) as u64;
        Self {
            client_challenge: rand::random(),
            now: unix * 10 + 116_444_736_000_000_000,
        }
    }
}

pub fn negotiate() -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(SIGNATURE);
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&OUR_FLAGS.to_le_bytes());
    // Empty domain and workstation: the server does not need them.
    out.extend_from_slice(&[0; 16]);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub flags: u32,
    pub server_challenge: [u8; 8],
    /// Attribute pairs, without the end marker.
    pub target_info: Vec<(u16, Vec<u8>)>,
}

pub fn parse_challenge(message: &[u8]) -> Result<Challenge> {
    let bad = || SsrsError::Protocol("the NTLM challenge is malformed".into());
    if message.get(..8) != Some(SIGNATURE) || read_u32(message, 8) != Some(2) {
        return Err(bad());
    }
    let flags = read_u32(message, 20).ok_or_else(bad)?;
    let server_challenge = message
        .get(24..32)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(bad)?;
    let mut target_info = Vec::new();
    if flags & TARGET_INFO != 0 {
        let length = usize::from(read_u16(message, 40).ok_or_else(bad)?);
        let offset = read_u32(message, 44).ok_or_else(bad)? as usize;
        let end = offset.checked_add(length).ok_or_else(bad)?;
        let mut rest = message.get(offset..end).ok_or_else(bad)?;
        while !rest.is_empty() {
            let id = read_u16(rest, 0).ok_or_else(bad)?;
            let length = usize::from(read_u16(rest, 2).ok_or_else(bad)?);
            if id == AV_EOL {
                break;
            }
            let value = rest.get(4..4 + length).ok_or_else(bad)?;
            target_info.push((id, value.to_vec()));
            rest = &rest[4 + length..];
        }
    }
    Ok(Challenge {
        flags,
        server_challenge,
        target_info,
    })
}

/// Answers a challenge. `host` becomes the target name `HTTP/host`;
/// `certificate_hash` is the server certificate's hash when TLS is in use.
pub fn authenticate(
    account: &Account,
    negotiate_message: &[u8],
    challenge_message: &[u8],
    host: &str,
    certificate_hash: Option<&[u8]>,
    entropy: Entropy,
) -> Result<Vec<u8>> {
    let challenge = parse_challenge(challenge_message)?;
    let has_timestamp = challenge
        .target_info
        .iter()
        .any(|(id, _)| *id == AV_TIMESTAMP);
    let time = challenge
        .target_info
        .iter()
        .find(|(id, _)| *id == AV_TIMESTAMP)
        .and_then(|(_, v)| v.as_slice().try_into().ok())
        .map_or(entropy.now, u64::from_le_bytes);

    let mut pairs = challenge.target_info.clone();
    // Servers that send a time expect the integrity code and the bindings.
    if has_timestamp {
        let flags = pairs
            .iter()
            .find(|(id, _)| *id == AV_FLAGS)
            .and_then(|(_, v)| v.as_slice().try_into().ok())
            .map_or(0, u32::from_le_bytes);
        pairs.retain(|(id, _)| !matches!(*id, AV_FLAGS | AV_TARGET_NAME | AV_CHANNEL_BINDINGS));
        pairs.push((AV_FLAGS, (flags | AV_FLAG_MIC).to_le_bytes().to_vec()));
        pairs.push((AV_TARGET_NAME, utf16(&format!("HTTP/{host}"))));
        pairs.push((
            AV_CHANNEL_BINDINGS,
            certificate_hash.map_or_else(|| vec![0; 16], |h| channel_bindings(h).to_vec()),
        ));
    }

    let key = ntowf_v2(account);
    let (nt_response, session_key) = nt_response(
        &key,
        &challenge.server_challenge,
        &entropy.client_challenge,
        time,
        &pairs,
    );
    let lm_response = if has_timestamp {
        vec![0; 24]
    } else {
        let mut lm = hmac_md5(
            &key,
            &[&challenge.server_challenge, &entropy.client_challenge],
        )
        .to_vec();
        lm.extend_from_slice(&entropy.client_challenge);
        lm
    };

    let fields = [
        lm_response,
        nt_response,
        utf16(&account.domain),
        utf16(&account.user),
        Vec::new(), // workstation
        Vec::new(), // session key
    ];
    let mut header = Vec::with_capacity(AUTHENTICATE_HEADER);
    let mut payload = Vec::new();
    header.extend_from_slice(SIGNATURE);
    header.extend_from_slice(&3u32.to_le_bytes());
    for field in &fields {
        let length = u16::try_from(field.len())
            .map_err(|_| SsrsError::Protocol("the NTLM challenge is too large".into()))?;
        header.extend_from_slice(&length.to_le_bytes());
        header.extend_from_slice(&length.to_le_bytes());
        header.extend_from_slice(&((AUTHENTICATE_HEADER + payload.len()) as u32).to_le_bytes());
        payload.extend_from_slice(field);
    }
    header.extend_from_slice(&(challenge.flags & OUR_FLAGS).to_le_bytes());
    header.extend_from_slice(&[0; 8]); // version
    header.extend_from_slice(&[0; 16]); // integrity code, filled in below
    debug_assert_eq!(header.len(), AUTHENTICATE_HEADER);
    header.extend_from_slice(&payload);
    if has_timestamp {
        let mic = hmac_md5(
            &session_key,
            &[negotiate_message, challenge_message, &header],
        );
        header[MIC_AT..MIC_AT + 16].copy_from_slice(&mic);
    }
    Ok(header)
}

/// `(response, session base key)`.
fn nt_response(
    key: &[u8; 16],
    server_challenge: &[u8; 8],
    client_challenge: &[u8; 8],
    time: u64,
    pairs: &[(u16, Vec<u8>)],
) -> (Vec<u8>, [u8; 16]) {
    let mut blob = vec![1, 1, 0, 0, 0, 0, 0, 0];
    blob.extend_from_slice(&time.to_le_bytes());
    blob.extend_from_slice(client_challenge);
    blob.extend_from_slice(&[0; 4]);
    for (id, value) in pairs {
        blob.extend_from_slice(&id.to_le_bytes());
        blob.extend_from_slice(&(value.len() as u16).to_le_bytes());
        blob.extend_from_slice(value);
    }
    blob.extend_from_slice(&[0; 4]); // end marker
    blob.extend_from_slice(&[0; 4]);
    let proof = hmac_md5(key, &[server_challenge, &blob]);
    let session_key = hmac_md5(key, &[&proof]);
    let mut response = proof.to_vec();
    response.extend_from_slice(&blob);
    (response, session_key)
}

fn ntowf_v2(account: &Account) -> [u8; 16] {
    let hash = md4(&utf16(account.password.expose()));
    let user: String = account.user.chars().map(upper).collect();
    hmac_md5(&hash, &[&utf16(&user), &utf16(&account.domain)])
}

/// Windows upper-cases one character to one character.
fn upper(c: char) -> char {
    let mut all = c.to_uppercase();
    match (all.next(), all.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

/// The hash that goes in the channel-binding attribute: `tls-server-end-point`
/// in a GSS channel bindings structure with no addresses.
fn channel_bindings(certificate_hash: &[u8]) -> [u8; 16] {
    let mut data = b"tls-server-end-point:".to_vec();
    data.extend_from_slice(certificate_hash);
    let mut structure = vec![0; 16];
    structure.extend_from_slice(&(data.len() as u32).to_le_bytes());
    structure.extend_from_slice(&data);
    Md5::digest(&structure).into()
}

fn hmac_md5(key: &[u8], parts: &[&[u8]]) -> [u8; 16] {
    let mut mac = <Hmac<Md5> as KeyInit>::new_from_slice(key).expect("HMAC takes any key length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn read_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// MD4 (RFC 1320). Only the Windows password hash needs it.
fn md4(message: &[u8]) -> [u8; 16] {
    let mut state: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let mut data = message.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&((message.len() as u64) * 8).to_le_bytes());
    const ORDER: [[usize; 16]; 3] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15],
        [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15],
    ];
    const SHIFT: [[u32; 4]; 3] = [[3, 7, 11, 19], [3, 5, 9, 13], [3, 9, 11, 15]];
    const ADD: [u32; 3] = [0, 0x5a82_7999, 0x6ed9_eba1];
    for block in data.as_chunks::<64>().0 {
        let mut x = [0u32; 16];
        for (word, bytes) in x.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*bytes);
        }
        let [mut a, mut b, mut c, mut d] = state;
        for round in 0..3 {
            for step in 0..16 {
                let f = match round {
                    0 => (b & c) | (!b & d),
                    1 => (b & c) | (b & d) | (c & d),
                    _ => b ^ c ^ d,
                };
                let next = a
                    .wrapping_add(f)
                    .wrapping_add(x[ORDER[round][step]])
                    .wrapping_add(ADD[round])
                    .rotate_left(SHIFT[round][step % 4]);
                (a, b, c, d) = (d, next, b, c);
            }
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(v);
        }
    }
    let mut out = [0; 16];
    for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *chunk = word.to_le_bytes();
    }
    out
}

/// The server's side, for the mock: builds a challenge and checks an answer
/// the way a domain controller would.
#[cfg(any(test, feature = "mock"))]
pub mod verify {
    use super::*;

    pub fn challenge(server_challenge: [u8; 8], with_timestamp: bool) -> Vec<u8> {
        let mut info = Vec::new();
        let mut pair = |id: u16, value: &[u8]| {
            info.extend_from_slice(&id.to_le_bytes());
            info.extend_from_slice(&(value.len() as u16).to_le_bytes());
            info.extend_from_slice(value);
        };
        pair(2, &utf16("CORP"));
        pair(1, &utf16("REPORTS"));
        if with_timestamp {
            pair(AV_TIMESTAMP, &Entropy::fresh().now.to_le_bytes());
        }
        pair(AV_EOL, &[]);
        let target = utf16("CORP");
        let mut out = Vec::new();
        out.extend_from_slice(SIGNATURE);
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(target.len() as u16).to_le_bytes());
        out.extend_from_slice(&(target.len() as u16).to_le_bytes());
        out.extend_from_slice(&56u32.to_le_bytes());
        out.extend_from_slice(&OUR_FLAGS.to_le_bytes());
        out.extend_from_slice(&server_challenge);
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&(info.len() as u16).to_le_bytes());
        out.extend_from_slice(&(info.len() as u16).to_le_bytes());
        out.extend_from_slice(&(56 + target.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0; 8]); // version
        out.extend_from_slice(&target);
        out.extend_from_slice(&info);
        out
    }

    /// Whether an authenticate message proves the account's password for this
    /// exchange, with a valid integrity code where one is promised.
    pub fn accepts(
        account: &Account,
        negotiate_message: &[u8],
        challenge_message: &[u8],
        answer: &[u8],
        certificate_hash: Option<&[u8]>,
    ) -> bool {
        check(
            account,
            negotiate_message,
            challenge_message,
            answer,
            certificate_hash,
        )
        .unwrap_or(false)
    }

    fn check(
        account: &Account,
        negotiate_message: &[u8],
        challenge_message: &[u8],
        answer: &[u8],
        certificate_hash: Option<&[u8]>,
    ) -> Option<bool> {
        if answer.get(..8)? != SIGNATURE || read_u32(answer, 8)? != 3 {
            return Some(false);
        }
        let field = |at: usize| {
            let length = usize::from(read_u16(answer, at)?);
            let offset = read_u32(answer, at + 4)? as usize;
            answer.get(offset..offset + length)
        };
        let nt = field(20)?;
        let same_user = field(36)?.eq(utf16(&account.user).as_slice())
            && field(28)?.eq(utf16(&account.domain).as_slice());
        if !same_user || nt.len() < 48 {
            return Some(false);
        }
        let server_challenge = parse_challenge(challenge_message).ok()?.server_challenge;
        let key = ntowf_v2(account);
        let (proof, blob) = nt.split_at(16);
        if hmac_md5(&key, &[&server_challenge, blob]) != proof {
            return Some(false);
        }
        let mut pairs = Vec::new();
        let mut rest = blob.get(28..)?;
        while let Some(id) = read_u16(rest, 0).filter(|id| *id != AV_EOL) {
            let length = usize::from(read_u16(rest, 2)?);
            pairs.push((id, rest.get(4..4 + length)?));
            rest = &rest[4 + length..];
        }
        let value = |wanted: u16| pairs.iter().find(|(id, _)| *id == wanted).map(|(_, v)| *v);
        if let Some(hash) = certificate_hash
            && value(AV_CHANNEL_BINDINGS)? != channel_bindings(hash)
        {
            return Some(false);
        }
        if value(AV_FLAGS).is_some_and(|f| f.first().is_some_and(|f| f & 2 != 0)) {
            let session_key = hmac_md5(&key, &[proof]);
            let mut blank = answer.to_vec();
            blank.get_mut(MIC_AT..MIC_AT + 16)?.fill(0);
            let mic = hmac_md5(
                &session_key,
                &[negotiate_message, challenge_message, &blank],
            );
            return Some(answer.get(MIC_AT..MIC_AT + 16)? == mic);
        }
        Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn md4_matches_rfc_1320() {
        for (input, expected) in [
            ("", "31d6cfe0d16ae931b73c59d7e0c089c0"),
            ("a", "bde52cb31de33e46245e05fbdbd6fb24"),
            ("abc", "a448017aaf21d8525fc10ae87aa6729d"),
            ("message digest", "d9130a8164549fe818874806e1c7014b"),
            (
                "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "e33b4ddc9c38f2199c3e7b164fcc0536",
            ),
        ] {
            assert_eq!(hex(&md4(input.as_bytes())), expected, "{input}");
        }
    }

    /// The worked NTLMv2 example in MS-NLMSSP 4.2.4.
    #[test]
    fn matches_the_published_example() {
        let account = Account {
            domain: "Domain".into(),
            user: "User".into(),
            password: Secret::new("Password"),
        };
        let key = ntowf_v2(&account);
        assert_eq!(hex(&key), "0c868a403bfd7a93a3001ef22ef02e3f");
        let pairs = [(2, utf16("Domain")), (1, utf16("Server"))];
        let (response, session_key) = nt_response(
            &key,
            &[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef],
            &[0xaa; 8],
            0,
            &pairs,
        );
        assert_eq!(hex(&response[..16]), "68cd0ab851e51c96aabc927bebef6a1c");
        assert_eq!(hex(&session_key), "8de40ccadbc14a82f15cb0ad0de95ca3");
    }

    #[test]
    fn answers_are_accepted_only_for_the_right_password_and_certificate() {
        let account = Account::parse("CORP\\ada", Secret::new("pässword"));
        let wrong = Account::parse("CORP\\ada", Secret::new("password"));
        let hello = negotiate();
        for with_timestamp in [true, false] {
            let challenge = verify::challenge([7; 8], with_timestamp);
            let answer = authenticate(
                &account,
                &hello,
                &challenge,
                "reports",
                Some(b"certificate"),
                Entropy::fresh(),
            )
            .unwrap();
            let accepts = |a: &Account, m: &[u8], c| verify::accepts(a, &hello, &challenge, m, c);
            assert!(accepts(&account, &answer, None));
            assert!(!accepts(&wrong, &answer, None));
            if with_timestamp {
                assert!(accepts(&account, &answer, Some(b"certificate")));
                assert!(!accepts(&account, &answer, Some(b"another")), "relayed");
                let mut changed = answer.clone();
                changed[60] ^= 1;
                assert!(!accepts(&account, &changed, None), "integrity code");
            }
        }
    }

    #[test]
    fn malformed_challenges_are_errors() {
        let good = verify::challenge([1; 8], true);
        for end in 0..good.len() - 4 {
            let _ = parse_challenge(&good[..end]);
        }
        assert!(parse_challenge(b"NTLMSSP\0").is_err());
        let mut lying = good.clone();
        lying[44..48].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_challenge(&lying).is_err());
    }

    #[test]
    fn account_names() {
        let a = Account::parse("CORP\\ada", Secret::default());
        assert_eq!((a.domain.as_str(), a.user.as_str()), ("CORP", "ada"));
        let a = Account::parse("ada@corp.example", Secret::default());
        assert_eq!(
            (a.domain.as_str(), a.user.as_str()),
            ("", "ada@corp.example")
        );
    }
}
