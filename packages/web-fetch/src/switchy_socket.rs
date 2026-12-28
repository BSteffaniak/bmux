//! The connections of [`crate::socket`] over `switchy_http`'s `WebSockets`.

use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use switchy_http::native::{Client, Transport, WsConnectError};
use switchy_http::ws::{CloseFrame, Error, Message, Reader, WebSocket, Writer};
use switchy_http_wire::Url;

use crate::address::AddressKind;
use crate::error::{NetworkError, NetworkErrorKind};
use crate::headers::HeaderList;
use crate::socket::{
    CloseReason, MAX_MESSAGE_BYTES, NetworkEnd, SocketAnswer, SocketEnd, SocketMessage,
    SocketRequest, ToSend, pair,
};
use crate::switchy_transport::map_error;
use crate::transport::HttpResponse;

/// How many messages are taken before other tasks of the thread have a turn.
const TURN_MESSAGES: usize = 32;

/// Opens a connection with `client`, gives it to `answer`, and then serves it until it is over.
/// `sleep` waits on the runtime of the client's sockets.
///
/// Nothing is served if `answer` says that nobody wants it any more. Dropping the future cuts
/// the connection; one that the page leaves ends by itself, after a close.
pub async fn serve<F: Future<Output = ()> + Send>(
    client: &Client,
    request: SocketRequest,
    answer: impl FnOnce(Result<SocketAnswer, NetworkError>) -> bool + Send,
    sleep: impl Fn(Duration) -> F + Send + Sync,
) {
    let (head, connection) = match connect(client, request).await {
        Ok(connected) => connected,
        Err(error) => {
            answer(Err(error));
            return;
        }
    };
    let Some(connection) = connection else {
        answer(Ok(SocketAnswer {
            head,
            socket: None,
            protocol: None,
        }));
        return;
    };
    let protocol = connection.protocol().map(ToOwned::to_owned);
    let (socket, end) = pair();
    if answer(Ok(SocketAnswer {
        head,
        socket: Some(socket),
        protocol,
    })) {
        run(connection, end, sleep).await;
    }
}

/// The server's answer, and the connection if it agreed.
async fn connect(
    client: &Client,
    SocketRequest { request, protocols }: SocketRequest,
) -> Result<(HttpResponse, Option<WebSocket<Transport>>), NetworkError> {
    // (`http` goes to `ws` and `https` to `wss`.)
    let url = request.url.as_str();
    let url = url
        .strip_prefix("http")
        .and_then(|rest| Url::parse(&format!("ws{rest}")).ok());
    let url = url.ok_or_else(|| {
        let message = format!("{} is not a URL for a socket", request.url);
        NetworkError::new(NetworkErrorKind::Scheme, message)
    })?;
    let mut builder = client
        .websocket_builder(&url)
        .headers(request.headers.to_wire())
        .limits(MAX_MESSAGE_BYTES, MAX_MESSAGE_BYTES);
    for protocol in protocols {
        builder = builder.protocol(protocol);
    }
    if let Some(timeout) = request.timeout {
        builder = builder.timeout(timeout);
    }
    let nearest = request.nearest;
    if nearest > AddressKind::Loopback {
        builder = builder.connect_to(move |address| AddressKind::of(address) >= nearest);
    }
    let answer = |head: &switchy_http_wire::Response| {
        HttpResponse::new(
            head.status,
            HeaderList::from_wire(&head.headers),
            Vec::new(),
        )
    };
    match builder.open().await {
        Ok(opened) => {
            let mut head = answer(&opened.head);
            head.address = opened.remote.map(|address| AddressKind::of(address.ip()));
            Ok((head, Some(opened.socket)))
        }
        Err(WsConnectError::Refused(head)) => Ok((answer(&head), None)),
        Err(WsConnectError::Http(error)) => Err(map_error(&error)),
        Err(error) => Err(NetworkError::new(
            NetworkErrorKind::Transport,
            error.to_string(),
        )),
    }
}

/// Why nothing more is received.
enum Over {
    Closed(CloseReason),
    /// The server broke the rules, and is told this code.
    Violation(u16, String),
    Broken(String),
}

/// Serves `connection` for the page that has the other end, until it is over.
async fn run<F: Future<Output = ()> + Send>(
    connection: WebSocket<Transport>,
    end: NetworkEnd,
    sleep: impl Fn(Duration) -> F + Send + Sync,
) {
    let (mut reader, mut writer) = connection.split();
    let over = {
        let mut receive = pin!(receive(&mut reader, &end));
        let mut send = pin!(send(&mut writer, &end));
        let mut late = pin!(async {
            let time = poll_fn(|cx| end.poll_closing(cx)).await;
            sleep(time).await;
        });
        let mut over = None;
        let mut outcome = None;
        poll_fn(|cx| {
            if over.is_none()
                && let Poll::Ready(why) = receive.as_mut().poll(cx)
            {
                match &why {
                    Over::Closed(reason) => {
                        let code = reason.as_ref().map(|(code, _)| (*code, String::new()));
                        end.say_farewell(code);
                    }
                    Over::Violation(code, _) => end.say_farewell(Some((*code, String::new()))),
                    Over::Broken(_) => {}
                }
                over = Some(why);
            }
            if outcome.is_none()
                && let Poll::Ready(result) = send.as_mut().poll(cx)
            {
                if result.is_err() {
                    // (What the server said before may still come.)
                    end.mute();
                }
                outcome = Some(result);
            }
            let is_done = match &over {
                Some(Over::Broken(_)) => true,
                Some(_) => outcome.is_some(),
                None => end.is_over() && outcome.is_some(),
            };
            if is_done || late.as_mut().poll(cx).is_ready() {
                return Poll::Ready(());
            }
            Poll::Pending
        })
        .await;
        match (over, outcome) {
            (Some(Over::Closed(reason)), _) => SocketEnd::clean(reason),
            (Some(Over::Violation(_, message)), _) => SocketEnd::unclean(Some(message)),
            // The page wanted the end, so nothing went wrong.
            _ if end.is_closing() => SocketEnd::unclean(None),
            (_, Some(Err(error))) => SocketEnd::unclean(Some(error)),
            (Some(Over::Broken(message)), _) => SocketEnd::unclean(Some(message)),
            _ => SocketEnd::unclean(Some("the connection took too long to end".to_owned())),
        }
    };
    end.end(over);
}

/// Gives the page what comes, until nothing does.
async fn receive(reader: &mut Reader<Transport>, end: &NetworkEnd) -> Over {
    let mut count = 0;
    loop {
        poll_fn(|cx| end.poll_room(cx)).await;
        match reader.next().await {
            Some(Ok(Message::Text(text))) => end.push(SocketMessage::Text(text)),
            Some(Ok(Message::Binary(data))) => end.push(SocketMessage::Binary(data)),
            Some(Ok(Message::Ping(data))) => end.ping(data),
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(frame))) => {
                return Over::Closed(frame.map(|frame| (frame.code, frame.reason)));
            }
            Some(Err(Error::Protocol(error))) => {
                return Over::Violation(error.close_code(), error.to_string());
            }
            Some(Err(error)) => return Over::Broken(error.to_string()),
            None => return Over::Broken("the server ended it without a close".to_owned()),
        }
        count += 1;
        if count == TURN_MESSAGES {
            count = 0;
            let mut is_later = false;
            poll_fn(|cx| {
                if std::mem::replace(&mut is_later, true) {
                    return Poll::Ready(());
                }
                cx.waker().wake_by_ref();
                Poll::Pending
            })
            .await;
        }
    }
}

/// Sends what there is to send, up to a close.
async fn send(writer: &mut Writer<Transport>, end: &NetworkEnd) -> Result<(), String> {
    loop {
        let (message, length) = match poll_fn(|cx| end.poll_send(cx)).await {
            ToSend::Message(message) => {
                let length = message.len();
                let message = match message {
                    SocketMessage::Text(text) => Message::Text(text),
                    SocketMessage::Binary(data) => Message::Binary(data),
                };
                (message, length)
            }
            ToSend::Pong(data) => (Message::Pong(data), 0),
            ToSend::Close(reason) => {
                let frame = reason.map(|(code, reason)| CloseFrame { code, reason });
                (Message::Close(frame), 0)
            }
        };
        (writer.send(&message).await).map_err(|error| error.to_string())?;
        end.sent(length);
        if matches!(message, Message::Close(_)) {
            return Ok(());
        }
    }
}
