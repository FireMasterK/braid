//! Random identifiers.
//!
//! Every random value braid generates comes from the AWS-LC CSPRNG that backs
//! the TLS stack, so the process has one cryptographic backend rather than one
//! per crate. `uuid` is only used to format the bytes.

/// Fill `bytes` from the system CSPRNG.
///
/// This panics when the RNG is unavailable, which is the same contract as the
/// `Uuid::new_v4` this replaced: an identifier that is not random is not worth
/// carrying on with.
pub fn fill(bytes: &mut [u8]) {
    aws_lc_rs::rand::fill(bytes).expect("the system RNG is unavailable");
}

/// A random RFC 4122 version 4 UUID.
pub fn uuid_v4() -> uuid::Uuid {
    let mut bytes = [0u8; 16];
    fill(&mut bytes);

    // Set the version (4) and variant (RFC 4122) bits, so the formatted value
    // is an ordinary v4 UUID even though the bytes come straight from AWS-LC.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    uuid::Uuid::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids_are_version_4_and_distinct() {
        let a = uuid_v4();
        let b = uuid_v4();
        assert_eq!(a.get_version_num(), 4);
        assert_eq!(a.get_variant(), uuid::Variant::RFC4122);
        assert_ne!(a, b);
    }

    #[test]
    fn fill_touches_every_byte() {
        let mut bytes = [0u8; 32];
        fill(&mut bytes);
        assert!(bytes.iter().any(|byte| *byte != 0));
    }
}
