//! AES, ECDSA, RSA and X.509 checked against vectors and certificates produced by OpenSSL
//! (Python `cryptography`, see the generator in the commit that added this file).
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use ap_crypto::aes::{Aes, cbc_encrypt, ctr_xor, gcm_open, gcm_seal};
use ap_crypto::p256::{EcdsaPrivateKey, EcdsaPublicKey};
use ap_crypto::rsa::{RsaPrivateKey, RsaPublicKey};
use ap_crypto::x509::{Certificate, PublicKey, verify_chain};
use ap_crypto::{CryptoError, from_hex, hex};

/// key, nonce, aad, plaintext, gcm, iv, ctr, cbc, ecdsa d, ecdsa public, ecdsa signature
const VECTORS: &[[&str; 11]] = &[
    [
        "73dd8fdbecc7777382da96302fcd8379",
        "a19dcb2f18724d241789cfe3",
        "",
        "b1a20a",
        "e489a07879a605e3186bac697dbae551856428",
        "98fb65f673a7bd9da6289f03d487100f",
        "02df02",
        "88c437e9e61c5d437e17dfc807c7b21a",
        "3b623457c7321cc007b37e14998092253deffa38e12b2b8f30b17d0b09208a66",
        "0479f2f0380b603cb55fb34cc578cc0949c5355ab2364316813ae6fd6d2d6b4c4a84dd55725ef7016977b7c02c1308294cd50cafcb63856d0bf2cf309b264eec27",
        "7c7a2826a6898b0a56a49d4eb3ee01967c8d4dcefa020cd3dda911a60e733588b15ce7601463c474af416243462127603710fec3246c5139b34ed9a34e3e621b",
    ],
    [
        "537097d732843ba34b7f01a91575a74768ff8dfeeed715b5",
        "4150c23a8349071190c41b66",
        "1bd84a6211f504",
        "d8af003635ede90d7860fab5656b1290a132c7ac4556164f5503f668c2ec1e22",
        "31cd896d37fb6621038423e532f1e3349e734f86b18896da98c0f09e0fdc9afadf2c8eccd5ef4513aa3312d38d344bf3",
        "3fb419020f77cc7c2dae8f30728230fc",
        "485d91043cb41678505254396a71a26dc1ea1cea3a312d1baf3a62acb5669c8f",
        "d9004a51a38b68d8400d55267de99385d3f42ff292198779d203dcc89d6ad08155f9813b4862b4a7b9e4440d9d37c559",
        "328a8e201dd377bf623d8eb7a4ca83b26b52b08d21870f0bc4ff64debb5d6b49",
        "04cd1e723271be3f884eb55ff476db7fe5f6153a3e7383b7eef701ea1f885c87a85c9fbda4e64c9f6fb3f1d1a52ba12f968867d3d1417c17f33c5768f72fcde259",
        "d0df980e387f6922971e6d6dccded85814b303965eb90f0edfccab42bed79bad58fe93d34113f3c7f3e08b1f57a91a9df8c7ce5bf8b670f51743f8b2b8071a6f",
    ],
    [
        "6bfd360045ddf8f9cd974dffe205352f64feda9aa493190afd2536714202c59c",
        "54d44b621213173595a23e03",
        "995e5f9f7420f5967bd59322dd62",
        "2ea0274fe83ad19c3fb93028bda1f08d32aff363e17b9a146b0c1a1b0983f6413dbdb464416bd2e7987d4b852cedb8fa11203a7a8fa7da9d9d124736ea",
        "4f5c65b9bb34634a80b78b196808595542d91ee651cee1ea3a1540a53bbab3b46917fa2f4a812df6d928df10ff918a66f088e7a329b0439d76ff0f823979bf1462ac6465c8e5dd19d05b635dfa",
        "ea34bf04114469723f0f0b2d485e8792",
        "00942120330501ab0755832d6680a0635235f1352f97b74f3890e2cbdd25da7d0819bf538b758304a635751334290238a115ab709cb2073be533f6bddf",
        "3141f6e07645b5684cc36a582f1e5a4447e61baa9f2ba3b260076b9c9a6c19f40cbb62b2e76f4aa6e76fee00a761a689dd6a981c5f6d31eed73bdfef75305313",
        "7d80cefa7349dbc4e414a8aa236eba1f5cb58b8e1799e72821af214af91acb8e",
        "04aecc52bc142b739fc7ad7d2b05dc837b39ea8f8f9a465a6e037e416cfe4558ea1b5c6d1f6d3408fdf90adb636b29e256ff825ed7d4fa674e8efffc0fc5437b18",
        "fcf76a116ee42df8ce901858a765444f25de52f51dd4d5a3cc7ff660584886b2ac6c93900df6919eb8ed040c79f084e9a744e95e1b272b5213873b1167021b3e",
    ],
    [
        "54a8bbb08595f2239708ec0479e95bb3",
        "4ff6080599a2137b11bb4f51",
        "22ff1213738b5ebc0be6efbcbcb421cbf6ea575a15",
        "af79e613dfdb6af1ca07dd7f92039fa9616195039b121417a31dfe41e16aba5463efbcb194757076d68a1584c083074f99167b053af5b21c7fc79da8eb7c41e5025e4d24ad9c33842bc0e757a8ee717fe43d5367aa4032a26ecd",
        "2a6d2348f8af4a856aeba9906c5626084106e019bcbcc61439ea44b8400338b636772d095c705fdb3c67ef85700a98881bafd6d27df905d88b321f4510f0d1dcbb13e3534587a6eed93ebe97752183730ca0b01b619b6642e77f9092d49d3a17de01ae183b1e8ba0693a",
        "cec1ea33e136623895eb513522227f59",
        "24ae9400cbe56e9e715489cc20227cb38cec97d2985130de342079335ef36e6873ab5b2f4f2868f92991b5f37382d74f073d5cd56a53217ef83cd06a586c10b84ec520b9c9a2489f46c73da57ee5b24589fe068cbe03df269b43",
        "6842d6e09d0aa19601e3eec77ac8203726aca629aac8e4b56ae4102e9b13765c4a02957aad99063dcef02c6b624606350e6fe36bbea8504bc7bd88085cfd9dd340f0b9935374d3ff9971ae0c4c04e4197574f50c60562497e2dd6a6253009f94",
        "7d7c6fe6f33335b6106b6a04b6125e0c0a62f486d945bbf3e5498256d64be5f1",
        "04a37eb1bf0f8fcbcb32d10b419d5c4a9dc49a9e38554c1ac4c1548a1c9764cd9d74ba329522ba4105fc8185531d0e7ad4e3c5ffa1ded60495ce81bb47fb77f0f2",
        "2da93353beb8b65eace79074713188e2c13e81d738004365688abaa15937edaa9552651640ecbcc49ffe4e046f1f5b67751f782fcd344c33f3c384725ff40ba5",
    ],
    [
        "46d22b1c737846ec36d46961a0857eac50b7d6d7fb9f7352",
        "13d40847df9b0aadb547925a",
        "4fa6ca9004a42267743006c4d4443cc724cb0cfba11d721ba189a7a3",
        "ce5ef513af3233d279412db602c17888b6092d3945c7588ab2f285809dffc12864d9cab3e7391669eee4b86321737432a0e3e801608c91a7e180cbd1f1577653a6fb3419b8ddd1cca4ecb71f363ee663fb16fa4f89facaee5243e8b7db045981150970578c6bc4467ceb0737cfde106dcc082c8855afc9",
        "23d157bd9916e84432914c98a4187af733e10217321aae2ba0a44efe02d1e52ec0e2eb0c8c9212227c86a2c19b1de7620e7553f054eedae385be65c386fe602fde3a18fca74bcb22adc1caf7eee21ecbf313af91b4448b136d18444c2a3920b443dcca683709a49f789fb2fdddfa6c6f6943b6dabc9ffc2619389df6693ee8ae26d1a16267792b",
        "ea237826ff84e6b984d7adb070f2e17e",
        "041e1ebc70a457a673b208daa7e0a5cf33b23c2be2de3476b17c54f6f0acc6c5e64af25c8542fec101ceeec50d38b88129b13912bf229e034bbbf66296519e12f73e6159688b1993fac5170b76bff5d5308cdacf3762009f0b324291537f274d6969100b80ad441c1fa3b4484ba090d836295d436e7212",
        "598f37223ec7c2933ce809ea39195c7aa7d6a685d4921d1b6d8c594339eacf15ccd230440cc1ea0f3841ebd06996dd3ea6c5136600b29aa21e3d90f7f32e8f2fce3da91ba9a5a017958b01802529da789b9d73619104e034f1ac51b630aab452033fa11e9ad93e9d16f4b2b3e8ed78be4704ae90ab86376b169fbf0f244d6c88",
        "4369b4d0707df76f38ae994ec201bf981605a2edb06670aaf2fbc7f99436245a",
        "04253a5697696d555c994276581f48d26d61064543c8ae8c7134436d1d4e1f3dbb233cec67a255f3ae295113a6986ab0e8a3e406861cb216cf8c1521f6f102d48f",
        "675199d388c8fa70202668a8fe2f2d70d6c1d83ec3af5c4ce12fc34d82652d2af0c1c67cd662bae9abbe4d3ff1cba2c5f815517575637c52eb44925b80e59d26",
    ],
    [
        "8f4ad4ba8fa32a8583d7e88f414fab61f4d8dee69c354dd924f78b8645927f33",
        "69891d80019a600789f80b84",
        "ea668bcdfd901f7d17b02a10ee897569ebf4ccec67443f797e20566fe6d0efe6eb7986",
        "511b316b9e07ec4221b3c7fa050931273a03af4852b95a3e9e7f1a7fbb951fda829f40b732b387e06f0560a269d3879d288934dda188a3378737d98a9c96db223beabda0cf58e72e509a50e4ec3137c7ff31e31822e33d21ba164263186fd5f06b8bcab4203367a0afcc04183391ae5be9d2f75c1db481a2c25780ffafd530cd127b1b0609c38d9d83e7917b25302f1d342cd728",
        "f0b481001233cd7cb6eaf72a9aadf31b12835a9b8d77893b3931f17228e0c675aeceda308edad94be62e61b8422df7f591d407c4b3b48345dbcf0d9bcd99cd76c82078de3322705becda3045097712f26647d02dbb1d68d95f78f816773e8b97c0b34d2785bcf1ec843566ea7361356ca14c36db4f68363cc946e0dc8c166930364a5dd48b89dffe852918257077414a4f19525ceedc8caed2c8a0bc3081b6b24a952cf5",
        "fd48edac18940f22f3ae7613c3185364",
        "1e92016bb1d17d95fc5839f30cac721e09de04cf1a1c1e5df3fd2ba853cf30bd96537f14926aa91454619047cf7d99023db47c911ab8e83423a8af378fc02849520d8404d63ea0896fe1e2c6f1405ee2b978ec24316af32b3e535325f7014bd37c88e80a6856a880db4ebad7f08dd3095118d110d138b77acd553173e0ad639c552a39b796462afb6c903d1bc0d74845ba50c424",
        "87513932954165c2535c8688da9bbb45c944482144901a6de0ece38b44025cc2eb069d1cc5fa5d23f7a828696613985019d34b40129505f2cc7c102eba68335ef92b627a956cb3a5589557071765610100284fa529e0212be76ec9dc8ce98202dbe8965294fe9816bd7cb1787f2fd8ff55c54600274139b7620866c78586c7690ce7fd88f10ec20b5561a26484a9ec44b436b3bcc65ae9b59d3bff4d7553315a",
        "2fc3822399d6891135c823a26e19ce135ac51cc883e9db776d2b653f778aae88",
        "043994e5d39ce57c87b0329f36e78ec4d2059c10f54a89d6d1dd3b7460d87df25cedcdfe4e50260233611c043eaaf488c22aaa5eab6b38c999127be67287038da1",
        "d4108169a22a7c9311b8b20d3a583b081dc8aa39fd4332fd1cfba4b4b45a6779340270ee62800564be61582ef753d3280e56c82329491856550591f330c2acc4",
    ],
];

const RSA_N: &str = "c38523905e7516d691cdf09088d996eddc425beafbe5782260d0caedb1cb54515c477dfbd3de418bb65505ad945a236e763ef92fd9004b082f94fccdd71602aba951a2bcb54a624358f157d354cbc7edaf7acd66e75cb50c3ac538a900ef4613a36dd168e49dd887c8694b2db488a3394706f13e825f52175d68e2f05e685d5b93706aba973d99e8fd8fc5c3fab91aba5901e5ad3d2da61d5c97d2c94ff9fb0910c7173ad51850e1916c417e8a2099a1ea80fbd3b9681498a216eb4e45611ff0027c4eda819d0512dd3d899343d92bca3cffe85740f8cc06d6c9205fa2f30ed1ca2bbcec260463735131be469a414c13f1c047b7deb6437310113f7af17ada0d";
const RSA_D: &str = "f4b2dc7502c2bd77d8634b2b43c58f04d7caa00a27d863d222ce82d5997ef062cdd5c146e5e81eab21e1fc33e7477e05f1823ee6ddf4ba9ddec488362b7525ed27013f65b8945a5c0f7a2880c524dac36400e8065c93c51883dff1046861b897e622106e9c3130f394a4b30230c0115d78c1fce0f97f1d83eb297f5ccb205d8a2f5804f7c464040f250dfe009da86e59db6b1fa28c6796afcaadcbecf1ab97013ce9cbf83e604ec460bde5a7f3c976454907d2c12dd65bc9133572fe003391ab8327def2ea208057aac2364f1275eff63565d8a134318284f36370427ef46a13401b354fee30f3a9f260c5a54c79d412dec5e56fa2bdca8e06955241760adfd";
const RSA_MSG: &[u8] = b"software cluster radar_app 1.2.0";
const RSA_V15: &str = "8f3f5975fef68051bd3ed2b162a8b339574766fd28a724a83c992b0176343154fab05442a3c4c0d1aba7964286325a037f81542f1e6ae7c88f54d1c8b737d3f7b886558354cc54c96266bd5d9097376492f6e962d5a28e82a1fe8f7ff7e301b3665531d449e823ffb735ed920f34e573675de91355997085b31ebecdb36d48b02e5baa62ccc33f65c6799efe433000a88e79b5f04c32b00daffcb907d430d126517b1c25454f3c9fb055cc7a4cfe514ef17b04480abe43e4993d43ca0f8bf48a656715ac74195cd2e41f57ce18006e96c09d9763b10fd7ee401653573c4e1134b10675cde34f6b32cd3b4124652a773814da7b2194fcf9007eac83522f3a20e0";
const RSA_PSS: &str = "7d356bd4a7bf96035f408a4cb888fee336a0147cb4591e7b4b0e572524145819c5648599e1aaa16d6c70ec27390a665c0633f5cd09596da06932014044790d3ab50d387c470a17fec1e3dc91da48a5e7bd9e32961db2ce8b365a50d49edaabe9f6f61fc80ad94d18b801423664b87ab472b2d9e617b126c469891b7d78b3d8590f39f7b000217fcf1f0cda197c7912bf96702005830c249ce80c14e9793c95c77079bb1feeacff468c51ad3fc208629425b6bf8ab5d032d9da9c3e666721317020e376f81377268053b358eaa2e54ed563496cf0b4bd793bfe92195454afe296f00c85e5d336c8afd1e211e403af5320f37a8f1305a1576a926861675ebd63af";
const LEAF_KEY: &str = "5e245ee5493b846fc779eeba1d75eb218119ed519ef3b75e3c9b6dfc80388ac4";

fn h(s: &str) -> Vec<u8> {
    let s = if s.len() % 2 == 1 {
        format!("0{s}")
    } else {
        s.to_owned()
    };
    from_hex(&s).unwrap()
}

#[test]
fn aes_modes_match_openssl() {
    for v in VECTORS {
        let (key, nonce, aad, pt) = (h(v[0]), h(v[1]), h(v[2]), h(v[3]));
        let nonce: [u8; 12] = nonce.try_into().unwrap();
        assert_eq!(hex(&gcm_seal(&key, &nonce, &aad, &pt).unwrap()), v[4]);
        assert_eq!(gcm_open(&key, &nonce, &aad, &h(v[4])).unwrap(), pt);
        let iv: [u8; 16] = h(v[5]).try_into().unwrap();
        let aes = Aes::new(&key).unwrap();
        let mut ctr = pt.clone();
        ctr_xor(&aes, &iv, &mut ctr);
        assert_eq!(hex(&ctr), v[6]);
        assert_eq!(hex(&cbc_encrypt(&aes, &iv, &pt)), v[7]);
    }
}

#[test]
fn ecdsa_matches_openssl() {
    for v in VECTORS {
        let d: [u8; 32] = h(v[8]).try_into().unwrap();
        let key = EcdsaPrivateKey::from_bytes(&d).unwrap();
        assert_eq!(hex(&key.public().to_sec1()), v[9]);
        assert_eq!(hex(&key.sign(&h(v[3]))), v[10]);
        let sig: [u8; 64] = h(v[10]).try_into().unwrap();
        EcdsaPublicKey::from_sec1(&h(v[9]))
            .unwrap()
            .verify(&h(v[3]), &sig)
            .unwrap();
    }
}

#[test]
fn rsa_matches_openssl() {
    let key = RsaPrivateKey::from_components(&h(RSA_N), &[1, 0, 1], &h(RSA_D)).unwrap();
    assert_eq!(hex(&key.sign_pkcs1v15(RSA_MSG).unwrap()), RSA_V15);
    let public = RsaPublicKey::new(&h(RSA_N), &[1, 0, 1]).unwrap();
    public.verify_pkcs1v15(RSA_MSG, &h(RSA_V15)).unwrap();
    public.verify_pss(RSA_MSG, &h(RSA_PSS)).unwrap();
    public
        .verify_pss(RSA_MSG, &key.sign_pss(RSA_MSG).unwrap())
        .unwrap();
    assert!(public.verify_pss(b"other", &h(RSA_PSS)).is_err());
}

fn load(name: &str) -> Certificate {
    let path = format!("{}/tests/fixtures/{name}.pem", env!("CARGO_MANIFEST_DIR"));
    Certificate::from_pem(&std::fs::read_to_string(path).unwrap())
        .unwrap()
        .remove(0)
}

const JULY_2026: i64 = 1_782_864_000; // 2026-07-01T00:00:00Z

#[test]
fn certificates_parse() {
    let leaf = load("leaf");
    assert_eq!(leaf.subject_cn.as_deref(), Some("ucm.package.signer"));
    assert_eq!(leaf.issuer_cn.as_deref(), Some("AP Update CA"));
    assert!(!leaf.is_ca);
    assert_eq!(leaf.not_before, 1_780_272_000); // 2026-06-01
    assert!(matches!(&leaf.public_key, PublicKey::Ed25519(k) if hex(k) == LEAF_KEY));
    let root = load("root");
    assert!(root.is_ca && root.path_len == Some(1));
    assert!(matches!(root.public_key, PublicKey::Rsa(_)));
    assert!(matches!(
        load("intermediate").public_key,
        PublicKey::EcdsaP256(_)
    ));
}

#[test]
fn chains_validate_across_rsa_ecdsa_and_ed25519() {
    let (root, inter) = (load("root"), load("intermediate"));
    let path = verify_chain(
        &load("leaf"),
        std::slice::from_ref(&inter),
        std::slice::from_ref(&root),
        JULY_2026,
    )
    .unwrap();
    assert_eq!(path, ["ucm.package.signer", "AP Update CA", "AP Root CA"]);

    let fail = |leaf: &str, inters: &[Certificate], now| {
        verify_chain(&load(leaf), inters, std::slice::from_ref(&root), now)
    };
    assert!(
        matches!(
            fail("leaf", &[], JULY_2026),
            Err(CryptoError::Certificate(_))
        ),
        "missing intermediate"
    );
    assert!(matches!(
        fail("expired", std::slice::from_ref(&inter), JULY_2026),
        Err(CryptoError::Certificate(_))
    ));
    assert!(
        matches!(
            fail("leaf", std::slice::from_ref(&inter), 1_900_000_000),
            Err(CryptoError::Certificate(_))
        ),
        "after expiry"
    );
    assert!(
        fail("forged", std::slice::from_ref(&inter), JULY_2026).is_err(),
        "signed by another key"
    );
    assert!(
        fail("deep", &[inter.clone(), load("sub_ca")], JULY_2026).is_err(),
        "path length 0 exceeded"
    );
    assert!(
        verify_chain(&load("leaf"), &[inter], &[], JULY_2026).is_err(),
        "untrusted root"
    );
}

#[test]
fn der_parser_survives_garbage() {
    let der = load("leaf").to_der().to_vec();
    for n in 0..der.len() {
        assert!(Certificate::from_der(&der[..n]).is_err());
    }
    let mut x = 0x1234_5678_9abc_def0u64;
    for _ in 0..3000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let mut d = der.clone();
        let i = usize::try_from(x % u64::try_from(d.len()).unwrap()).unwrap();
        d[i] ^= x.to_le_bytes()[1] | 1;
        let _ = Certificate::from_der(&d);
    }
}
