//! The HTTP client gpui loads `img(url)` through (album art). gpui only ships
//! the trait and a client that fails every request.

use futures::TryStreamExt;
use futures::future::{BoxFuture, FutureExt};
use gpui::http_client::{
    AsyncBody, HttpClient, Inner, Request, RequestTimeout, Response, Url, http::HeaderValue,
};

pub struct ReqwestClient {
    client: reqwest::Client,
    user_agent: HeaderValue,
    /// reqwest needs a tokio reactor, and gpui polls from its own executor.
    runtime: tokio::runtime::Handle,
}

impl ReqwestClient {
    /// Must be called on a tokio runtime, which then drives the requests.
    /// Fails on a system without CA certificates.
    pub fn new(user_agent: &'static str) -> reqwest::Result<Self> {
        Self::build(user_agent, reqwest::Client::builder())
    }

    fn build(user_agent: &'static str, builder: reqwest::ClientBuilder) -> reqwest::Result<Self> {
        let user_agent = HeaderValue::from_static(user_agent);
        Ok(Self {
            client: builder
                .user_agent(user_agent.clone())
                .connect_timeout(std::time::Duration::from_secs(10))
                .build()?,
            user_agent,
            runtime: tokio::runtime::Handle::current(),
        })
    }
}

impl HttpClient for ReqwestClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        Some(&self.user_agent)
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    /// Redirects follow reqwest's default policy: it is set per client, not
    /// per request, and gpui's image loader always asks to follow them.
    fn send(
        &self,
        request: Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        let (parts, body) = request.into_parts();
        let mut request = self
            .client
            .request(parts.method, parts.uri.to_string())
            .headers(parts.headers);
        if let Some(RequestTimeout(timeout)) = parts.extensions.get() {
            request = request.timeout(*timeout);
        }
        let request = match body.0 {
            Inner::Empty => request,
            Inner::Bytes(bytes) => request.body(bytes.into_inner()),
            Inner::AsyncReader(_) => {
                return async { anyhow::bail!("streamed request bodies are not supported") }
                    .boxed();
            }
        };

        let runtime = self.runtime.clone();
        async move {
            // Dropping the set aborts the request along with this future.
            let mut requests = tokio::task::JoinSet::new();
            requests.spawn_on(request.send(), &runtime);
            let mut response = requests
                .join_next()
                .await
                .expect("one request was spawned")??;

            let mut builder = Response::builder()
                .status(response.status())
                .version(response.version());
            if let Some(headers) = builder.headers_mut() {
                *headers = std::mem::take(response.headers_mut());
            }
            let body = response
                .bytes_stream()
                .map_err(std::io::Error::other)
                .into_async_read();
            Ok(builder.body(AsyncBody::from_reader(body))?)
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::AsyncReadExt;
    use std::io::{Read, Write};

    /// gpui awaits the response and reads its body off the tokio runtime.
    #[test]
    fn follows_redirects_and_streams_the_body_off_the_runtime() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let replies = [
                "HTTP/1.1 302 Found\r\nlocation: /cover\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\ncover",
            ];
            replies.map(|reply| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                stream.write_all(reply.as_bytes()).unwrap();
                String::from_utf8(request).unwrap()
            })
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let client = {
            let _guard = runtime.enter();
            // No roots: the test must not depend on the system's.
            let builder = reqwest::Client::builder().tls_certs_only([]);
            ReqwestClient::build("gpuishell", builder).unwrap()
        };

        let body = futures::executor::block_on(async {
            let mut response = client
                .get(&format!("http://{address}/art"), ().into(), true)
                .await
                .unwrap();
            assert!(response.status().is_success());
            let mut body = String::new();
            response.body_mut().read_to_string(&mut body).await.unwrap();
            body
        });
        assert_eq!(body, "cover");

        let requests = server.join().unwrap();
        assert!(requests[1].starts_with("GET /cover "));
        assert!(requests[0].contains("user-agent: gpuishell"));
    }
}
