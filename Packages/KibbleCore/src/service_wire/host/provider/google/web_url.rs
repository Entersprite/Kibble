use std::{borrow::Cow, fmt::Write, format, string::String};

pub(super) fn https_avatar(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let delimiter = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(delimiter);
    let (user_info, host_port) = authority
        .rsplit_once('@')
        .map_or((None, authority), |(u, h)| (Some(u), h));
    let (host, port) = if let Some(literal) = host_port.strip_prefix('[') {
        let (host, port) = literal.split_once(']')?;
        if host.is_empty() || !component_is_valid(host, |byte| reg_name(byte) || byte == b':') {
            return None;
        }
        (Cow::Owned(format!("[{host}]")), port)
    } else {
        let (host, port) = host_port
            .find(':')
            .map_or((host_port, ""), |split| host_port.split_at(split));
        (hostname(host)?, port)
    };
    if !port.is_empty()
        && !port
            .strip_prefix(':')
            .is_some_and(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let mut url = format!("{scheme}://");
    if let Some(user_info) = user_info {
        let (user, password) = user_info
            .split_once(':')
            .map_or((user_info, None), |(user, password)| (user, Some(password)));
        url.push_str(&encode_component(user, reg_name));
        if let Some(password) = password {
            url.push(':');
            url.push_str(&encode_component(password, reg_name));
        }
        url.push('@');
    }
    url.push_str(&host);
    url.push_str(port);
    let (before_fragment, fragment) = tail
        .split_once('#')
        .map_or((tail, None), |(p, f)| (p, Some(f)));
    let (path, query) = before_fragment
        .split_once('?')
        .map_or((before_fragment, None), |(p, q)| (p, Some(q)));
    url.push_str(&encode_component(path, path_byte));
    for (separator, value) in [('?', query), ('#', fragment)] {
        if let Some(value) = value {
            url.push(separator);
            url.push_str(&encode_component(value, |byte| {
                path_byte(byte) || byte == b'?'
            }));
        }
    }
    Some(url)
}

fn hostname(host: &str) -> Option<Cow<'_, str>> {
    if host.is_empty() {
        return None;
    }
    if host.is_ascii() {
        return component_is_valid(host, reg_name).then_some(Cow::Borrowed(host));
    }
    let ascii = idna::domain_to_ascii(host).ok()?;
    (!ascii.is_empty() && component_is_valid(&ascii, reg_name)).then_some(Cow::Owned(ascii))
}

fn reg_name(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=".contains(&byte)
}

fn path_byte(byte: u8) -> bool {
    reg_name(byte) || b":@/".contains(&byte)
}

fn component_is_valid(value: &str, allowed: impl Fn(u8) -> bool) -> bool {
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            if !(0..2).all(|_| bytes.next().is_some_and(|digit| digit.is_ascii_hexdigit())) {
                return false;
            }
        } else if !allowed(byte) {
            return false;
        }
    }
    true
}

fn encode_component(value: &str, allowed: impl Fn(u8) -> bool) -> Cow<'_, str> {
    if component_is_valid(value, &allowed) {
        return Cow::Borrowed(value);
    }
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if allowed(byte) {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("writing to String is infallible");
        }
    }
    Cow::Owned(encoded)
}
