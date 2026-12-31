//! The server side of SOCKS5 (RFC 1928), with usernames (RFC 1929).

use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr},
};

use compact_str::{CompactString, format_compact};
use http::Uri;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

use super::auth::Credentials;

pub const VERSION: u8 = 5;

const NO_AUTH: u8 = 0;
const USERNAME: u8 = 2;
const NO_ACCEPTABLE_METHOD: u8 = 0xFF;
const USERNAME_VERSION: u8 = 1;
const CONNECT: u8 = 1;
const IPV4: u8 = 1;
const DOMAIN: u8 = 3;
const IPV6: u8 = 4;

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum Reply {
    Succeeded = 0,
    GeneralFailure = 1,
    CommandNotSupported = 7,
    AddressTypeNotSupported = 8,
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

async fn read_with_length<S>(stream: &mut S) -> io::Result<Vec<u8>>
where
    S: AsyncRead + Unpin,
{
    let length = stream.read_u8().await?;
    let mut bytes = vec![0; length.into()];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

/// Reads the username and the password, if the client has them, which then have
/// to be answered.
pub async fn read_credentials<S>(stream: &mut S, required: bool) -> io::Result<Option<Credentials>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if stream.read_u8().await? != VERSION {
        return Err(invalid("not SOCKS5"));
    }
    let methods = read_with_length(stream).await?;
    if methods.contains(&USERNAME) {
        stream.write_all(&[VERSION, USERNAME]).await?;
        if stream.read_u8().await? != USERNAME_VERSION {
            return Err(invalid("unknown version of the username request"));
        }
        let username = read_with_length(stream).await?;
        let password = read_with_length(stream).await?;
        Ok(Some(Credentials {
            username: String::from_utf8(username).map_err(invalid)?,
            password: String::from_utf8(password).map_err(invalid)?,
        }))
    } else if methods.contains(&NO_AUTH) && !required {
        stream.write_all(&[VERSION, NO_AUTH]).await?;
        Ok(None)
    } else {
        stream.write_all(&[VERSION, NO_ACCEPTABLE_METHOD]).await?;
        Err(invalid("no authentication method in common"))
    }
}

pub async fn answer_credentials<S>(stream: &mut S, accepted: bool) -> io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    stream.write_all(&[USERNAME_VERSION, u8::from(!accepted)]).await
}

/// Reads where the client wants to connect.
pub async fn read_destination<S>(stream: &mut S) -> io::Result<Uri>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let [version, command, _reserved, address_type] = {
        let mut request = [0; 4];
        stream.read_exact(&mut request).await?;
        request
    };
    if version != VERSION {
        return Err(invalid("not SOCKS5"));
    }
    let host: CompactString = match address_type {
        IPV4 => format_compact!("{}", Ipv4Addr::from_bits(stream.read_u32().await?)),
        IPV6 => format_compact!("[{}]", Ipv6Addr::from_bits(stream.read_u128().await?)),
        DOMAIN => CompactString::from_utf8(read_with_length(stream).await?).map_err(invalid)?,
        _ => {
            reply(stream, Reply::AddressTypeNotSupported).await?;
            return Err(invalid("unknown address type"));
        }
    };
    let port = stream.read_u16().await?;
    if command != CONNECT {
        reply(stream, Reply::CommandNotSupported).await?;
        return Err(invalid("only CONNECT is supported"));
    }
    let destination = Uri::try_from(format!("{host}:{port}")).ok();
    if let Some(destination) =
        destination.filter(|destination| destination.host().is_some_and(|host| !host.is_empty()))
    {
        Ok(destination)
    } else {
        reply(stream, Reply::GeneralFailure).await?;
        Err(invalid("the host is not valid"))
    }
}

pub async fn reply<S>(stream: &mut S, reply: Reply) -> io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    // The address the proxy connected from, which nobody uses.
    stream.write_all(&[VERSION, reply as u8, 0, IPV4, 0, 0, 0, 0, 0, 0]).await
}

#[cfg(test)]
mod tests {
    use std::io;

    use http::Uri;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, duplex};

    use super::{answer_credentials, read_credentials, read_destination};

    // What the server makes of these bytes, and what it answers.
    async fn exchange<T>(
        sent: &[u8],
        serve: impl AsyncFnOnce(&mut tokio::io::DuplexStream) -> io::Result<T>,
    ) -> (io::Result<T>, Vec<u8>) {
        let (mut client, mut server) = duplex(1024);
        client.write_all(sent).await.unwrap();
        client.shutdown().await.unwrap();
        let result = serve(&mut server).await;
        drop(server);
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        (result, answer)
    }

    async fn destination(request: &[u8]) -> (io::Result<Uri>, Vec<u8>) {
        exchange(request, async |stream| read_destination(stream).await).await
    }

    #[tokio::test]
    async fn credentials_are_optional() {
        let (credentials, answer) =
            exchange(&[5, 1, 0], async |stream| read_credentials(stream, false).await).await;
        assert!(credentials.unwrap().is_none());
        assert_eq!(answer, [5, 0]);

        let (credentials, answer) =
            exchange(b"\x05\x02\x00\x02\x01\x0acountry-us\x01x", async |stream| {
                let credentials = read_credentials(stream, false).await?;
                answer_credentials(stream, true).await?;
                Ok(credentials)
            })
            .await;
        let credentials = credentials.unwrap().unwrap();
        assert_eq!(credentials.username, "country-us");
        assert_eq!(credentials.password, "x");
        assert_eq!(answer, [5, 2, 1, 0]);
    }

    #[tokio::test]
    async fn an_unknown_way_to_authenticate_is_refused() {
        // The last one has no password where one is needed.
        for (methods, required) in [(&[5, 1, 1], false), (&[5, 1, 0], true)] {
            let (credentials, answer) =
                exchange(methods, async |stream| read_credentials(stream, required).await).await;
            assert!(credentials.is_err());
            assert_eq!(answer, [5, 0xFF]);
        }
    }

    #[tokio::test]
    async fn a_destination_is_a_name_or_an_address() {
        let (name, _) = destination(b"\x05\x01\x00\x03\x09site.test\x01\xbb").await;
        assert_eq!(name.unwrap(), "site.test:443");
        let (ipv4, _) = destination(&[5, 1, 0, 1, 192, 0, 2, 1, 0, 80]).await;
        assert_eq!(ipv4.unwrap(), "192.0.2.1:80");
        let ipv6 = [
            [5, 1, 0, 4].as_slice(),
            &[0x20, 1, 0x0D, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            &[1, 187],
        ];
        let (ipv6, _) = destination(&ipv6.concat()).await;
        assert_eq!(ipv6.unwrap(), "[2001:db8::1]:443");
    }

    #[tokio::test]
    async fn what_cannot_be_done_is_refused_with_the_right_code() {
        for (request, code) in [
            // BIND.
            (b"\x05\x02\x00\x03\x09site.test\x01\xbb".as_slice(), 7),
            // No such address type.
            (&[5, 1, 0, 9], 8),
            // Not a host.
            (b"\x05\x01\x00\x03\x03a/b\x01\xbb", 1),
            (b"\x05\x01\x00\x03\x00\x01\xbb", 1),
        ] {
            let (result, answer) = destination(request).await;
            drop(result.unwrap_err());
            assert_eq!(answer, [5, code, 0, 1, 0, 0, 0, 0, 0, 0], "{request:?}");
        }
    }
}
