use super::*;

mod facts;

#[test]
fn webhook_endpoint_accepts_only_literal_http_loopback() {
    for (url, address, path) in [
        ("http://127.0.0.1:8080/events", "127.0.0.1:8080", "/events"),
        ("http://[::1]/events", "[::1]:80", "/events"),
    ] {
        let (bound, route) = endpoint(url).unwrap();
        assert_eq!(bound, address.parse().unwrap());
        assert_eq!(route, path);
    }
    for url in [
        "http://0.0.0.0/events",
        "http://[::]/events",
        "http://192.0.2.1/events",
        "http://localhost/events",
        "https://127.0.0.1/events",
        "http://user:password@127.0.0.1/events",
        "http://127.0.0.1/events?key=value",
        "http://127.0.0.1/events#key",
    ] {
        assert!(endpoint(url).is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn only_one_signature_over_the_exact_bytes_is_accepted() {
    // RFC 4231 test case 1.
    let key = Hmac::new_from_slice(&[0x0b; 20]).unwrap();
    let signature = HeaderValue::from_static(
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
    );
    let mut headers = HeaderMap::new();
    assert_eq!(
        signed_body(&key, &headers, Body::from("Hi There")).await,
        Err(StatusCode::UNAUTHORIZED)
    );
    headers.insert(SIGNATURE, signature.clone());
    assert_eq!(
        signed_body(&key, &headers, Body::from("Hi There"))
            .await
            .unwrap(),
        "Hi There"
    );
    assert_eq!(
        signed_body(&key, &headers, Body::from("Hi There\n")).await,
        Err(StatusCode::UNAUTHORIZED)
    );
    assert_eq!(
        signed_body(&key, &headers, Body::from(vec![0; MAX_BODY + 1])).await,
        Err(StatusCode::PAYLOAD_TOO_LARGE)
    );
    headers.append(SIGNATURE, signature);
    assert_eq!(
        signed_body(&key, &headers, Body::from("Hi There")).await,
        Err(StatusCode::UNAUTHORIZED)
    );
}

#[cfg(unix)]
#[test]
fn signing_key_requires_a_private_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let file = tempfile::NamedTempFile::new().unwrap();
    let path = file.path();
    std::fs::write(path, "shared key\r\n").unwrap();
    let mut key = signing_key(path).unwrap();
    key.update(b"test");
    let mut expected = Hmac::<Sha256>::new_from_slice(b"shared key").unwrap();
    expected.update(b"test");
    key.verify_slice(&expected.finalize().into_bytes()).unwrap();

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(signing_key(path).is_err());
}

mod recording;
