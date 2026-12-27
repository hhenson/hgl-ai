use note_send::Endpoint;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test(start_paused = true)]
async fn a_line_with_two_operations_does_neither_in_either_order() {
    let (p, handler) = begun("impl", None).await;
    let endpoint = Endpoint::bind().await.unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let good = says(true, Some(H1), "new").to_string();
    let read = r#"{"doc":"doc.rules"}"#;
    let ask = async {
        let mut lines = Vec::new();
        for (prepared, key, relay) in [
            (good.as_str(), "read", read),
            (good.as_str(), "read", "null"),
            (good.as_str(), "send", r#"{"kind":7}"#),
            (good.as_str(), "draft", "{}"),
            ("null", "read", read),
            (r#"{"turn_id":"x"}"#, "read", read),
        ] {
            let one = format!(r#""prepared":{prepared}"#);
            let other = format!(r#""{key}":{relay}"#);
            lines.push(format!("{one},{other}"));
            lines.push(format!("{other},{one}"));
        }
        lines.push(r#""unrelated":1"#.into());
        for text in &lines {
            let mut socket = tokio::net::TcpStream::connect(endpoint.address())
                .await
                .unwrap();
            let text = format!("{{\"token\":\"{}\",{text}}}\n", endpoint.token());
            socket.write_all(text.as_bytes()).await.unwrap();
            let mut reply = String::new();
            BufReader::new(socket).read_line(&mut reply).await.unwrap();
            let reply: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(reply, error("not one operation"), "{text}");
        }
        // An unrelated field is legal beside the one operation.
        let mut socket = tokio::net::TcpStream::connect(endpoint.address())
            .await
            .unwrap();
        let token = endpoint.token();
        let text = format!("{{\"token\":\"{token}\",\"other\":1,\"prepared\":{good}}}\n");
        assert!(doc(&handler).await["turn"].get("prepared").is_none());
        assert!(turns(&p).is_empty());
        socket.write_all(text.as_bytes()).await.unwrap();
        let mut reply = String::new();
        BufReader::new(socket).read_line(&mut reply).await.unwrap();
        assert!(reply.starts_with(r#"{"accepted":"#), "{reply}");
        stop.send_replace(true);
    };
    tokio::join!(endpoint.serve(stopped, &handler), ask);
}
