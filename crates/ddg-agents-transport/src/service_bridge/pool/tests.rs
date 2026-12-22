use super::*;

#[test]
fn service_pool_strict_envelope_and_max_payload() {
    for bad in [
        "0\tC\t\n",
        "01\tC\t\n",
        "1\tCC\t\n",
        "1\tO\t{}\n",
        "1\tE\t{}\n",
        "1\tE\tFETCH_FAILED\textra\n",
        "1\tE\tFETCH_FAILED\r\n",
        "1\tE\tFETCH_FAILED\nextra\n",
        "1\tC\tFETCH_FAILED\n",
        "1\tC\t",
        "1\tD\t\n",
    ] {
        assert!(parse(bad.as_bytes()).is_err(), "{bad:?}");
    }
    let payload = vec![b'x'; MAX_BROWSER_EVENT_LINE - 1];
    let line = record(u64::MAX, 'D', &payload);
    let (id, op, decoded) = parse(&line).unwrap();
    assert_eq!((id, op, decoded.len()), (u64::MAX, b'D', payload.len()));
    assert!(parse(&record(1, 'D', &vec![b'x'; MAX_BROWSER_EVENT_LINE])).is_err());
}

#[test]
fn service_pool_error_codes_are_allowlisted() {
    for code in [
        "CHROME_LAUNCH_FAILED",
        "CONTEXT_CREATE_FAILED",
        "CDP_ATTACH_FAILED",
        "POOL_LIMIT_EXCEEDED",
        "CONTROL_QUEUE_OVERFLOW",
        "INVALID_BOOTSTRAP",
        "INVALID_CONTROL",
        "FETCH_FAILED",
        "CHROME_DISCONNECTED",
        "CONTEXT_FAILED",
    ] {
        let line = record(1, 'E', code.as_bytes());
        let (_, _, payload) = parse(&line).unwrap();
        let error = context_error(payload).to_string();
        assert!(error.ends_with(&format!(" [{code}]")));
        assert!(error.starts_with(|c: char| c.is_ascii_alphabetic()));
    }
    let legacy = context_error(parse(b"1\tE\t\n").unwrap().2).to_string();
    let unknown = context_error(parse(b"1\tE\tSECRET_TOKEN_42\n").unwrap().2).to_string();
    assert_eq!(legacy, "The Browser context failed. Reopen Browser.");
    assert_eq!(unknown, legacy);
}

#[tokio::test]
async fn service_pool_read_failure_redacts_io_error() {
    struct FailingReader;
    impl AsyncRead for FailingReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other(
                "https://secret.example/token /private/profile",
            )))
        }
    }
    let pool = Pool {
        state: Mutex::new(State {
            writer: None,
            lanes: HashMap::new(),
            first: 1,
            last: 1,
        }),
        abort: Default::default(),
        finished: watch::channel(false).1,
    };
    assert_eq!(
        pool.read(FailingReader)
            .await
            .unwrap_err()
            .error()
            .to_string(),
        Failure::Read.error().to_string()
    );
}

#[cfg(unix)]
const PEER: &str = r#"
separator=$(printf '\t')
while IFS= read -r line; do
    id=${line%%"$separator"*}
    rest=${line#*"$separator"}
    op=${rest%%"$separator"*}
    payload=${rest#*"$separator"}
    case "$op:$payload" in
        'D:"fail"') exit 1;;
        'D:"hang"') hang=1;;
        'D:"child-fail"') printf '%s\tE\tCDP_ATTACH_FAILED\n' "$id"; continue;;
        'D:"bad-protocol"') printf '%s\tE\thttps://secret.example/token /private/profile\n' "$id"; continue;;
        'D:"break-writer"') exec 0<&-; printf '%s\tD\t"ready"\n' "$id"; exec /bin/sleep 60;;
        'D:"final-error"')
            exec 0<&-
            printf '%s\tD\t"ready"\n' "$id"
            /bin/sleep 1
            printf '%s\tE\tCHROME_DISCONNECTED\n' "$id"
            exit 1;;
        C:) printf '%s\tD\t"late"\n%s\tC\t\n' "$id" "$id"; continue;;
    esac
    printf '%s\tD\t%s\n' "$id" "$payload"
done
if [ "${hang:-}" = 1 ]; then exec /bin/sleep 60; fi
"#;

#[cfg(unix)]
fn spawn(id: u64) -> io::Result<Arc<Pool>> {
    let child = Command::new("/bin/sh")
        .arg("-c")
        .arg(PEER)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    Ok(Pool::spawn(child, id))
}

#[cfg(unix)]
#[tokio::test]
async fn service_pool_shares_demuxes_fails_and_restarts_after_hung_eof() {
    let current = tokio::sync::Mutex::new(Current {
        pool: None,
        last: 0,
    });
    timeout(Duration::from_secs(12), async {
        let (mut a, a_output, a_closed) = open_in(&current, None, spawn).await.unwrap();
        let (mut b, b_output, b_closed) = open_in(&current, Some(b"{\"boot\":true}\n"), spawn)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&a.pool, &b.pool));
        let mut a_output = BufReader::new(a_output).lines();
        let mut b_output = BufReader::new(b_output).lines();
        assert_eq!(
            a_output.next_line().await.unwrap().unwrap(),
            r#"{"remote":false}"#
        );
        assert_eq!(
            b_output.next_line().await.unwrap().unwrap(),
            r#"{"remote":true}"#
        );
        assert_eq!(
            b_output.next_line().await.unwrap().unwrap(),
            r#"{"boot":true}"#
        );
        a.send(b"\"child-fail\"\n", None).await.unwrap();
        assert_eq!(
            a_closed.await.unwrap().unwrap_err().to_string(),
            context_error(b"CDP_ATTACH_FAILED").to_string()
        );
        let (mut c, c_output, c_closed) = open_in(&current, None, spawn).await.unwrap();
        assert!(c.id > b.id);
        assert!(Arc::ptr_eq(&c.pool, &b.pool));
        drop(a);
        b.send(b"\"still-live\"\n", None).await.unwrap();
        assert_eq!(
            b_output.next_line().await.unwrap().unwrap(),
            "\"still-live\""
        );
        c.send(b"\"fail\"\n", None).await.unwrap();
        for closed in [b_closed, c_closed] {
            assert_eq!(
                closed.await.unwrap().unwrap_err().to_string(),
                Failure::Process.error().to_string()
            );
        }
        let (mut d, d_output, _) = open_in(&current, None, spawn).await.unwrap();
        assert!(!Arc::ptr_eq(&c.pool, &d.pool));
        let mut d_output = BufReader::new(d_output).lines();
        let _ = d_output.next_line().await.unwrap();
        d.send(b"\"hang\"\n", None).await.unwrap();
        assert_eq!(d_output.next_line().await.unwrap().unwrap(), "\"hang\"");
        let retired = d.pool.clone();
        let last = d.id;
        drop(d);
        let (e, _, _) = open_in(&current, None, spawn).await.unwrap();
        assert!(
            *retired.finished.borrow(),
            "prior engine is reaped before opening the next one"
        );
        assert!(e.id > last);
        assert!(!Arc::ptr_eq(&e.pool, &retired));
        let mut finished = e.pool.finished.clone();
        drop(e);
        finished.wait_for(|&done| done).await.unwrap();
        drop((b, c, c_output));
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn service_pool_distinguishes_protocol_and_write_failures() {
    for (command, failure) in [
        (b"\"bad-protocol\"\n".as_slice(), Failure::Protocol),
        (b"\"break-writer\"\n", Failure::Write),
    ] {
        let current = tokio::sync::Mutex::new(Current {
            pool: None,
            last: 0,
        });
        timeout(SHUTDOWN_TIMEOUT + Duration::from_secs(4), async {
            let (mut input, output, closed) = open_in(&current, None, spawn).await.unwrap();
            input.send(command, None).await.unwrap();
            if matches!(failure, Failure::Write) {
                let mut output = BufReader::new(output).lines();
                assert!(output.next_line().await.unwrap().is_some());
                assert_eq!(output.next_line().await.unwrap().unwrap(), "\"ready\"");
                let error = input.send(b"{}\n", None).await.unwrap_err();
                assert!(error.get_ref().unwrap().is::<LaneEnded>());
            }
            assert_eq!(
                closed.await.unwrap().unwrap_err().to_string(),
                failure.error().to_string()
            );
        })
        .await
        .unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn service_pool_delivers_final_error_after_stdin_breaks() {
    let current = tokio::sync::Mutex::new(Current {
        pool: None,
        last: 0,
    });
    timeout(Duration::from_secs(4), async {
        let (mut a, output, mut a_closed) = open_in(&current, None, spawn).await.unwrap();
        let (_b, _output, b_closed) = open_in(&current, None, spawn).await.unwrap();
        a.send(b"\"final-error\"\n", None).await.unwrap();
        let mut output = BufReader::new(output).lines();
        assert!(output.next_line().await.unwrap().is_some());
        assert_eq!(output.next_line().await.unwrap().unwrap(), "\"ready\"");
        let error = a.send(b"{}\n", None).await.unwrap_err();
        assert!(error.get_ref().unwrap().is::<LaneEnded>());
        assert!(a.pool.state.lock().unwrap().writer.is_none());
        assert_eq!(
            a_closed.try_recv().unwrap_err(),
            oneshot::error::TryRecvError::Empty
        );
        assert_eq!(
            a_closed.await.unwrap().unwrap_err().to_string(),
            context_error(b"CHROME_DISCONNECTED").to_string()
        );
        assert_eq!(
            b_closed.await.unwrap().unwrap_err().to_string(),
            Failure::Write.error().to_string()
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires DDG_TEST_NODE and a system Chromium"]
async fn service_pool_real_node_probes_two_contexts_and_exits() {
    let node = PathBuf::from(env::var_os("DDG_TEST_NODE").unwrap());
    let entry = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../ddg-plugin-browser/service-browser.mjs")
        .canonicalize()
        .unwrap();
    timeout(Duration::from_secs(25), async {
        let (mut a, a_output, _) = open(&node, &entry, None).await.unwrap();
        let (mut b, b_output, _) = open(&node, &entry, None).await.unwrap();
        assert!(Arc::ptr_eq(&a.pool, &b.pool));
        async fn probe(input: &mut Input, output: Output) -> BrowserFrame {
            let mut output = BufReader::new(output).lines();
            for capture_id in 1..=12 {
                let request = encode_view(BrowserViewOp::Probe {
                    width: 320,
                    height: 200,
                    capture_id: Some(capture_id),
                })
                .unwrap();
                input.send(&request, None).await.unwrap();
                if let Ok(Some(ViewRecord { view })) = timeout(Duration::from_secs(1), async {
                    while let Some(line) = output.next_line().await.unwrap() {
                        if let Ok(record) = serde_json::from_str::<ViewRecord>(&line) {
                            if record.view.capture_id == Some(capture_id) {
                                return Some(record);
                            }
                        }
                    }
                    None
                })
                .await
                {
                    return view;
                }
            }
            panic!("missing pooled probe response");
        }
        let (a_frame, b_frame) = tokio::join!(probe(&mut a, a_output), probe(&mut b, b_output));
        assert!(a_frame.jpeg.is_empty() && b_frame.jpeg.is_empty());
        assert_ne!(a_frame.target, b_frame.target);
        let mut finished = b.pool.finished.clone();
        drop((a, b));
        finished.wait_for(|&done| done).await.unwrap();
    })
    .await
    .unwrap();
}
