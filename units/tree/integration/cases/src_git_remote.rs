#[test]
fn cancellation_closes_the_reader_without_writer_eof() {
    use std::io::Write;
    let (reader, mut writer) = UnixStream::pair().unwrap();
    let (cancel, stop) = UnixStream::pair().unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| drain(reader, &stop));
        writer.write_all(b"output").unwrap();
        drop(cancel);
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    });
    assert!(writer.write_all(b"still open").is_err());
}
