use super::{frame, sent};
use kibble_core::{
    channel::Failure,
    channel_host::{Action, Channel, HttpRequest, ResponseMode, Termination},
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    thread,
    time::Duration,
};

#[test]
fn a_loopback_transport_rotates_credentials_pings_and_reopens_at_the_committed_aid() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || serve(listener));
    let mut channel = Channel::new(40);

    let (register, request) = sent(channel.connect(), ResponseMode::Registration);
    let mut response = request_http(address, request, "COMPASS=initial");
    let (_, headers) = read_head(&mut response);
    let rotated = field(&headers, "Set-Cookie");
    let (stream, request) = sent(channel.registered(register, "x1"), ResponseMode::OpenStream);
    let mut backchannel = request_http(address, request, rotated);
    let (status, headers) = read_head(&mut backchannel);
    let (ping, request) = sent(
        channel.opened(
            stream,
            status,
            Some(field(&headers, "X-HTTP-Initial-Response").as_bytes()),
        ),
        ResponseMode::InitialPing,
    );
    let mut ping_response = request_http(address, request, rotated);
    let (status, _) = read_head(&mut ping_response);
    assert_eq!(status, 200);
    let mut step = channel.ping_accepted(ping);
    let mut delivered = Vec::new();
    while let Some(Action::Read { stream: active, .. }) = step.action {
        assert_eq!(active, stream);
        let mut bytes = [0; 3];
        let size = backchannel.read(&mut bytes).unwrap();
        if size == 0 {
            step = channel.ended(stream, "x2");
            break;
        }
        step = channel.receive(stream, &bytes[..size], |arrays| {
            delivered.extend(arrays.iter().map(|a| (a.aid, a.json.to_vec())));
            true
        });
    }
    assert_eq!(
        delivered,
        vec![(17, r#"["message","🦊"]"#.as_bytes().to_vec())]
    );

    let (reopen, request) = sent(step, ResponseMode::OpenStream);
    let mut response = request_http(address, request, rotated);
    let (status, headers) = read_head(&mut response);
    let stopped = channel.opened(
        reopen,
        status,
        Some(field(&headers, "X-HTTP-Initial-Response").as_bytes()),
    );
    assert_eq!(stopped.retire_stream, Some(reopen));
    assert!(matches!(
        stopped.action,
        Some(Action::Terminated(Termination::Channel(
            Failure::HttpStatus(401)
        )))
    ));
    server.join().unwrap();
}

fn serve(listener: TcpListener) {
    let mut register = accept(&listener);
    let (line, headers) = read_lines(&mut register);
    assert_eq!(
        line,
        "GET /u/2/webchannel/register?ignore_compass_cookie=1 HTTP/1.1"
    );
    assert_eq!(field(&headers, "Cookie"), "COMPASS=initial");
    assert_eq!(field(&headers, "Content-Type"), "application/x-protobuf");
    register
        .get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nSet-Cookie: COMPASS=rotated\r\nContent-Length: 0\r\n\r\n")
        .unwrap();

    let mut stream = accept(&listener);
    let (line, headers) = read_lines(&mut stream);
    assert_eq!(
        line,
        "GET /u/2/webchannel/events?VER=8&RID=41&t=1&zx=x1&CVER=22&%24req=count%3D1%26ofs%3D0%26req0_data%3D%255B%255D&SID=null HTTP/1.1"
    );
    assert_eq!(field(&headers, "Cookie"), "COMPASS=rotated");
    write!(
        stream.get_mut(),
        "HTTP/1.1 200 OK\r\nX-HTTP-Initial-Response: [[0,[\"c\",\"synthetic\"]]]\r\n\r\n"
    )
    .unwrap();
    let mut ping = accept(&listener);
    let (line, headers) = read_lines(&mut ping);
    assert_eq!(
        line,
        "POST /u/2/webchannel/events?VER=8&RID=42&t=1&SID=synthetic&AID=0 HTTP/1.1"
    );
    assert_eq!(field(&headers, "Cookie"), "COMPASS=rotated");
    assert_eq!(
        field(&headers, "Content-Type"),
        "application/x-www-form-urlencoded"
    );
    let mut body = vec![0; field(&headers, "Content-Length").parse().unwrap()];
    ping.read_exact(&mut body).unwrap();
    assert_eq!(
        &body,
        b"count=1&ofs=1&req0_data=%5Bnull%2C%5B1%2Cnull%2C1%2Cnull%2C1%2Ctrue%5D%5D"
    );
    // Hold the ping response body open until the client has read and reopened
    // the backchannel. A client waiting for that body cannot make progress.
    ping.get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n")
        .unwrap();
    stream
        .get_mut()
        .write_all(&frame(r#"[[17,["message","🦊"]]]"#))
        .unwrap();
    drop(stream);

    let mut reopen = accept(&listener);
    let (line, headers) = read_lines(&mut reopen);
    assert_eq!(
        line,
        "GET /u/2/webchannel/events?VER=8&RID=rpc&SID=synthetic&t=1&zx=x2&CI=0&TYPE=xmlhttp&AID=17 HTTP/1.1"
    );
    assert_eq!(field(&headers, "Cookie"), "COMPASS=rotated");
    reopen
        .get_mut()
        .write_all(
            b"HTTP/1.1 401 Unauthorized\r\nX-HTTP-Initial-Response: {\r\nContent-Length: 0\r\n\r\n",
        )
        .unwrap();
    drop(ping);
}

fn request_http(address: SocketAddr, request: HttpRequest, cookie: &str) -> BufReader<TcpStream> {
    let mut socket = socket(TcpStream::connect_timeout(&address, Duration::from_secs(3)).unwrap());
    let method = if request.metadata.post { "POST" } else { "GET" };
    write!(
        socket,
        "{method} /u/2/{}?{} HTTP/1.1\r\nHost: {address}\r\nCookie: {cookie}\r\n",
        request.metadata.path, request.query
    )
    .unwrap();
    if let Some(content_type) = request.metadata.content_type {
        write!(socket, "Content-Type: {content_type}\r\n").unwrap();
    }
    if let Some(body) = request.body {
        write!(socket, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        socket.write_all(&body).unwrap();
    } else {
        socket.write_all(b"\r\n").unwrap();
    }
    BufReader::new(socket)
}

fn accept(listener: &TcpListener) -> BufReader<TcpStream> {
    BufReader::new(socket(listener.accept().unwrap().0))
}

fn socket(socket: TcpStream) -> TcpStream {
    let timeout = Some(Duration::from_secs(3));
    socket.set_read_timeout(timeout).unwrap();
    socket.set_write_timeout(timeout).unwrap();
    socket.set_nodelay(true).unwrap();
    socket
}

fn read_lines(socket: &mut BufReader<TcpStream>) -> (String, Vec<String>) {
    let mut first = String::new();
    socket.read_line(&mut first).unwrap();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        assert_ne!(socket.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        headers.push(line.trim_end().to_owned());
    }
    (first.trim_end().to_owned(), headers)
}

fn read_head(socket: &mut BufReader<TcpStream>) -> (i64, Vec<String>) {
    let (line, headers) = read_lines(socket);
    let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, headers)
}

fn field<'a>(headers: &'a [String], name: &str) -> &'a str {
    headers
        .iter()
        .find_map(|line| {
            let (key, body) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| body.trim())
        })
        .unwrap()
}
