use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread::{self, JoinHandle},
    time::Duration,
};

/// Return a canned response for each connection and retain the actual wire
/// requests for comparison with the assistant's previews.
pub fn origin(replies: Vec<String>) -> (String, JoinHandle<Vec<(String, String)>>) {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let task = thread::spawn(move || {
        let mut requests = vec![];
        for body in replies {
            let (mut stream, _) = socket.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
            }
            let len = headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, n)| n.trim().parse().unwrap());
            let mut input = vec![0; len];
            reader.read_exact(&mut input).unwrap();
            requests.push((headers, String::from_utf8(input).unwrap()));
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: session=private-value\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        }
        requests
    });
    (url, task)
}
