use std::env;
use std::time::Duration;

use openai::{
    Credentials,
    chat::{ChatCompletion, ChatCompletionMessage},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

/// Send an HTTP error response to the client.
async fn send_error(socket: &mut tokio::net::TcpStream, status: &str, message: &str) {
    let response = format!(
        "HTTP/1.1 {}\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{}",
        status,
        message.len(),
        message
    );
    let _ = socket.write_all(response.as_bytes()).await;
}

#[tokio::main]
async fn main() {
    _ = dotenv::dotenv();

    let model = env::var("OPENAI_MODEL").unwrap_or("gpt-4.1-nano".to_string());
    let listen_addr = env::var("LISTEN_ADDR").unwrap_or("127.0.0.1:8080".to_string());
    let max_request_size: usize = env::var("MAX_REQUEST_SIZE")
        .unwrap_or("65536".to_string())
        .parse()
        .unwrap_or(65536);
    let request_timeout_secs: u64 = env::var("REQUEST_TIMEOUT_SECS")
        .unwrap_or("30".to_string())
        .parse()
        .unwrap_or(30);
    let request_timeout = Duration::from_secs(request_timeout_secs);

    let creds = Credentials::from_env();
    let messages = vec![ChatCompletionMessage {
        role: openai::chat::ChatCompletionMessageRole::System,
        content: Some(include_str!("../system_prompt.txt").to_string()),
        name: None,
        function_call: None,
        tool_call_id: None,
        tool_calls: None,
    }];

    let listener = match tokio::net::TcpListener::bind(&listen_addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("Failed to bind to {}: {}", listen_addr, err);
            std::process::exit(1);
        }
    };

    println!("Listening on http://{}", listener.local_addr().unwrap());

    loop {
        let (mut socket, _peer) = match listener.accept().await {
            Ok(conn) => conn,
            Err(err) => {
                eprintln!("Failed to accept connection: {}", err);
                continue;
            }
        };
        let creds = creds.clone();
        let model = model.clone();
        let messages = messages.clone();
        tokio::spawn(async move {
            let mut messages = messages.clone();
            let peer_addr = match socket.peer_addr() {
                Ok(addr) => addr,
                Err(_) => return,
            };
            let peer_str = format!("{:?}", peer_addr);

            loop {
                let mut buf = vec![];
                loop {
                    let mut temp_buf = [0u8; 2048];
                    let read_result = timeout(request_timeout, socket.read(&mut temp_buf)).await;
                    match read_result {
                        Ok(Ok(0)) => return, // connection closed
                        Ok(Ok(n)) => {
                            buf.extend_from_slice(&temp_buf[..n]);
                            if buf.len() > max_request_size {
                                eprintln!("[{}] Request too large ({} bytes)", peer_str, buf.len());
                                send_error(&mut socket, "413 Payload Too Large", "Request exceeds maximum size").await;
                                return;
                            }
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Ok(Err(err)) => {
                            eprintln!("[{}] Failed to read from socket: {}", peer_str, err);
                            return;
                        }
                        Err(_elapsed) => {
                            eprintln!("[{}] Request timed out", peer_str);
                            send_error(&mut socket, "408 Request Timeout", "Request timed out").await;
                            return;
                        }
                    }
                }

                let request = String::from_utf8_lossy(&buf);
                println!("[{}] Received request: \n{}", peer_str, request);
                messages.push(ChatCompletionMessage {
                    role: openai::chat::ChatCompletionMessageRole::User,
                    content: Some(request.into_owned()),
                    name: None,
                    function_call: None,
                    tool_call_id: None,
                    tool_calls: None,
                });
                println!("[{}] Sending messages to model", peer_str);
                let completion = match ChatCompletion::builder(&model, messages.clone())
                    .credentials(creds.clone())
                    .create()
                    .await
                {
                    Ok(val) => val,
                    Err(err) => {
                        eprintln!("[{}] Failed to create chat completion: {}", peer_str, err);
                        send_error(&mut socket, "502 Bad Gateway", "Upstream model request failed").await;
                        return;
                    }
                };
                let returned_message = match completion.choices.first() {
                    Some(val) => val.message.content.clone().unwrap(),
                    None => {
                        "HTTP/1.1 500 Internal Server Error\r\n\r\nNo choices returned".to_string()
                    }
                };
                // find the \r\n\r\n
                let mut parts = returned_message.split("\r\n\r\n").collect::<Vec<&str>>();
                if parts.len() < 2 {
                    parts = returned_message.split("\n\n").collect::<Vec<&str>>();
                }
                let headers = parts.get(0).unwrap_or(&"");
                // the rest is the body
                let body = parts[1..].join("\n\n");

                // remove lines Content-Length and the HTTP header from the string
                let headers = headers
                    .lines()
                    .filter(|line| {
                        !line.starts_with("Content-Length") && !line.starts_with("HTTP/1.1")
                    })
                    .collect::<Vec<&str>>()
                    .join("\r\n");
                // add http header and content length at the beginning again
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{}\r\n\r\n{}",
                    body.len(),
                    headers,
                    body
                );
                println!(
                    "[{}] Responding with {} byte(s)",
                    peer_str,
                    response.len()
                );
                println!("[{}] Response: \n{}", peer_str, response);
                if let Err(err) = socket.write_all(response.as_bytes()).await {
                    eprintln!("[{}] Failed to write to socket: {}", peer_str, err);
                    return;
                }
            }
        });
    }
}
