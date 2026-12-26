use tr_crypto::encoding::{from_base64, from_hex, sha1_from_base32, to_base64, to_hex};
use tr_crypto::hash::{Sha1, crc32c, sha1, sha256};
use tr_crypto::mse::{Cipher, KeyPair, Role};
use tr_crypto::{password, random};

/// 2^a mod P for the private key 1, 2, ... 20. Computed with Python.
const PUBLIC_KEY: &str = "96e112dab29e8c5272accb9b17b26887ce54a144a4e3b697c7d159b7a817e556b0918db2b4c658e02a87f7e5fb14b18a553e084cbf3dad2d30f16596ccb982d406258c61b30c5c1dae2ddc60bdbd48d79896312aad63238c39e1a633821eb693";

/// (2^768 - 1)^a mod P, for the same private key. The base is larger than P.
const LARGE_BASE_SECRET: &str = "82c3267215ffe2bb1124e8b7660a70d0f7054e08ecf932d8a911fda3a2119ec818f216308807fb70d7442f161c57034ca27018e90b28e79b611a9fd9bbe5c62690d1da9006e8e79ba1b8ba2141742824a2af367fa3f3d37fecf996ba27c65e41";

#[test]
fn key_exchange() {
    let pair = KeyPair::from_private_key(std::array::from_fn(|i| i as u8 + 1));
    assert_eq!(PUBLIC_KEY, to_hex(pair.public_key()));
    assert_eq!(LARGE_BASE_SECRET, to_hex(&pair.shared_secret(&[0xFF; 96])));

    let (a, b, c) = (KeyPair::random(), KeyPair::random(), KeyPair::random());
    assert_eq!(
        a.shared_secret(b.public_key()),
        b.shared_secret(a.public_key())
    );
    assert_ne!(
        a.shared_secret(b.public_key()),
        c.shared_secret(b.public_key())
    );
}

#[test]
fn encrypts_both_directions() {
    let info_hash = std::array::from_fn(|i| i as u8);
    let (a, b) = (KeyPair::random(), KeyPair::random());
    let a_secret = a.shared_secret(b.public_key());
    let b_secret = b.shared_secret(a.public_key());

    for sender in [Role::Initiator, Role::Receiver] {
        let text = b"@#)C$@)#(*%bvkdjfhwbc039bc4603756VB3)";
        let mut data = *text;
        let mut encrypt = Cipher::new(sender, &a_secret, &info_hash);
        let mut decrypt = Cipher::new(sender, &b_secret, &info_hash);

        // the stream does not depend on how the data is split
        let (first, second) = data.split_at_mut(5);
        encrypt.apply(first);
        encrypt.apply(second);
        assert_ne!(text, &data);
        decrypt.apply(&mut data);
        assert_eq!(text, &data);

        encrypt.disable();
        assert!(!encrypt.is_active());
        encrypt.apply(&mut data);
        assert_eq!(text, &data);
    }
}

#[test]
fn hashes() {
    let expected = "a94a8fe5ccb19ba61c4c0873d391e987982fbbd3";
    assert_eq!(expected, to_hex(&sha1(&[b"test"])));
    assert_eq!(expected, to_hex(&sha1(&[b"te", b"", b"st"])));
    let mut hasher = Sha1::new();
    hasher.update(b"te");
    hasher.update(b"st");
    assert_eq!(expected, to_hex(&hasher.finish()));
    assert_eq!(
        "1f74648e50a6a6708ec54ab327a163d5536b7ced",
        to_hex(&sha1(&[b"1", b"22", b"333"]))
    );
    assert_eq!(
        "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
        to_hex(&sha256(&[b"te", b"st"]))
    );
    assert_eq!(0xE306_9283, crc32c(b"123456789"));
    assert_eq!(0, crc32c(b""));
}

#[test]
fn hex() {
    let text = "a94a8fe5ccb19ba61c4c0873d391e987982fbbd3";
    let digest: [u8; 20] = from_hex(text).unwrap();
    assert_eq!(text, to_hex(&digest));
    assert_eq!(Some(digest), from_hex(&text.to_uppercase()));
    for bad in [
        "",
        "a94a8fe5ccb19ba61c4c0873d391e987982fbbd",
        "a94a8fe5ccb19ba61c4c0873d391e987982fbbd33",
        "a94a8fe5ccb19ba61c4cz873d391e987982fbbd3",
        "a94a8fe5ccb19  61c4c0873d391e987982fbbd3",
        "+94a8fe5ccb19ba61c4c0873d391e987982fbbd3",
    ] {
        assert_eq!(None, from_hex::<20>(bad), "{bad}");
    }
}

#[test]
fn base32() {
    // both spellings of one info-hash
    let digest = from_hex("d2354010a3ca4ade5b7427bb093a62a3899ff381");
    assert_eq!(digest, sha1_from_base32("2I2UAEFDZJFN4W3UE65QSOTCUOEZ744B"));
    assert_eq!(digest, sha1_from_base32("2i2uaefdzjfn4w3ue65qsotcuoez744b"));
    assert_eq!(None, sha1_from_base32("2I2UAEFDZJFN4W3UE65QSOTCUOEZ744"));
    assert_eq!(None, sha1_from_base32("2I2UAEFDZJFN4W3UE65QSOTCUOEZ7441"));
}

#[test]
fn base64() {
    assert_eq!("WU9ZTyE=", to_base64(b"YOYO!"));
    assert_eq!(b"YOYO!", &from_base64(b"WU9ZTyE=")[..]);
    assert_eq!(b"YOYO!", &from_base64(b"WU9Z\r\nTyE")[..]);
    assert_eq!("", to_base64(b""));
    assert!(from_base64(b"").is_empty());

    for len in 1..=1024 {
        let mut buffer = vec![0; len];
        random::fill(&mut buffer);
        assert_eq!(buffer, from_base64(to_base64(&buffer).as_bytes()));
    }
}

#[test]
fn passwords() {
    // hashes from files written by earlier versions, with several salt lengths
    for (hash, text) in [
        ("{15ad0621b259a84d24dcd4e75b09004e98a3627bAMbyRHJy", "test"),
        (
            "{10e2d7acbb104d970514a147cd16d51dfa40fb3c0OSwJtOL",
            "QNY)(*#$B)!_X$B !_B#($^!)*&$%CV!#)&$C!@$(P*)",
        ),
        ("{a94a8fe5ccb19ba61c4c0873d391e987982fbbd3", "test"),
        (
            "{d209a21d3bc4f8fc4f8faf347e69f3def597eb170pySy4ai1ZPMjeU1",
            "test",
        ),
    ] {
        assert!(password::is_hash(hash));
        assert!(password::matches(hash, text));
        assert!(!password::matches(hash, "etst"));
    }

    let hashes: std::collections::HashSet<_> = (0..4096).map(|_| password::hash("test")).collect();
    assert_eq!(4096, hashes.len());
    assert!(hashes.iter().all(|hash| password::matches(hash, "test")));

    assert!(!password::is_hash("test"));
    assert!(!password::is_hash("{short"));
    assert!(!password::matches("test", "test"));
}

#[test]
fn random_numbers() {
    assert!((0..100_000).all(|_| random::below(100) < 100));
    assert_eq!(0, random::below(0));
    assert_ne!(random::bytes::<32>(), random::bytes::<32>());
}
