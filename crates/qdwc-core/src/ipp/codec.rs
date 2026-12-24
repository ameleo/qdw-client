// SPDX-License-Identifier: GPL-3.0-only

//! The little IPP this client speaks itself (RFC 8010): a Get-Printer-Attributes request for a
//! printer's identity, and its response's attributes. The requests the guest sends pass
//! untouched.

/// The operation-attributes group.
const OPERATION_ATTRIBUTES: u8 = 0x01;
const END_OF_ATTRIBUTES: u8 = 0x03;
/// Out-of-band values (unsupported, unknown, no-value…), which carry nothing: 0x10 to 0x1f.
const OUT_OF_BAND: std::ops::RangeInclusive<u8> = 0x10..=0x1f;
const TEXT_WITH_LANGUAGE: u8 = 0x35;
const NAME_WITH_LANGUAGE: u8 = 0x36;
const URI: u8 = 0x45;
const KEYWORD: u8 = 0x44;
const CHARSET: u8 = 0x47;
const NATURAL_LANGUAGE: u8 = 0x48;
const GET_PRINTER_ATTRIBUTES: u16 = 0x000b;

/// The attributes a printer's identity takes.
pub const IDENTITY: [&str; 4] = [
    "printer-device-id",
    "printer-uuid",
    "printer-name",
    "printer-make-and-model",
];

fn attribute(out: &mut Vec<u8>, tag: u8, name: &str, value: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&(name.len() as u16).to_be_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(value);
}

/// A Get-Printer-Attributes request for `uri`, asking for `attributes`. IPP 1.1, which every
/// IPP printer takes.
pub fn get_printer_attributes(uri: &str, request_id: u32, attributes: &[&str]) -> Vec<u8> {
    let mut out = vec![1, 1];
    out.extend_from_slice(&GET_PRINTER_ATTRIBUTES.to_be_bytes());
    out.extend_from_slice(&request_id.to_be_bytes());
    out.push(OPERATION_ATTRIBUTES);
    attribute(&mut out, CHARSET, "attributes-charset", b"utf-8");
    attribute(
        &mut out,
        NATURAL_LANGUAGE,
        "attributes-natural-language",
        b"en",
    );
    attribute(&mut out, URI, "printer-uri", uri.as_bytes());
    for (i, name) in attributes.iter().enumerate() {
        // The next values of a multi-valued attribute come without a name.
        let attribute_name = if i == 0 { "requested-attributes" } else { "" };
        attribute(&mut out, KEYWORD, attribute_name, name.as_bytes());
    }
    out.push(END_OF_ATTRIBUTES);
    out
}

/// An IPP response: its status, and its attributes' values.
#[derive(Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    /// Each value, with its attribute's name and its tag; a collection's members under the
    /// collection's name. A name is shared by its values: a value without one costs no copy of
    /// it, however long.
    attributes: Vec<(std::sync::Arc<str>, u8, Vec<u8>)>,
}

impl Response {
    /// Whether the status is one of the successful ones (0x0000 to 0x00ff).
    pub fn ok(&self) -> bool {
        self.status < 0x0100
    }

    /// The first value of `name`, as text: `None` when it has none (an out-of-band value). A
    /// text or name with its language (RFC 8010, section 3.9), as a printer gives them in
    /// another language than the request's, is its text.
    pub fn text(&self, name: &str) -> Option<String> {
        let (_, tag, value) = self.attributes.iter().find(|(n, _, _)| &**n == name)?;
        if OUT_OF_BAND.contains(tag) {
            return None;
        }
        let text = if matches!(*tag, TEXT_WITH_LANGUAGE | NAME_WITH_LANGUAGE) {
            with_language(value)?
        } else {
            value
        };
        Some(String::from_utf8_lossy(text).into_owned())
    }

    /// Every `uri` value of `name`.
    pub fn uris(&self, name: &str) -> Vec<String> {
        self.attributes
            .iter()
            .filter(|(n, tag, _)| &**n == name && *tag == URI)
            .map(|(_, _, value)| String::from_utf8_lossy(value).into_owned())
            .collect()
    }
}

/// The text of a textWithLanguage or nameWithLanguage value: its language's length and the
/// language, then the text's length and the text.
fn with_language(value: &[u8]) -> Option<&[u8]> {
    let language = usize::from(u16::from_be_bytes(value.get(..2)?.try_into().ok()?));
    let at = 2 + language;
    let length = usize::from(u16::from_be_bytes(value.get(at..at + 2)?.try_into().ok()?));
    value.get(at + 2..at + 2 + length)
}

/// Reads an encoded IPP response; `None` when it is not one.
pub fn parse(body: &[u8]) -> Option<Response> {
    let status = u16::from_be_bytes(body.get(2..4)?.try_into().ok()?);
    let mut attributes: Vec<(std::sync::Arc<str>, u8, Vec<u8>)> = Vec::new();
    let mut at = 8;
    loop {
        let tag = *body.get(at)?;
        at += 1;
        if tag == END_OF_ATTRIBUTES {
            break;
        }
        // A group starts.
        if tag < 0x10 {
            continue;
        }
        let name_len = usize::from(u16::from_be_bytes(body.get(at..at + 2)?.try_into().ok()?));
        at += 2;
        let name = body.get(at..at + name_len)?;
        at += name_len;
        let value_len = usize::from(u16::from_be_bytes(body.get(at..at + 2)?.try_into().ok()?));
        at += 2;
        let value = body.get(at..at + value_len)?;
        at += value_len;
        // A nameless value is the next of the attribute before, or a collection's member.
        let name = if name.is_empty() {
            match attributes.last() {
                Some((last, _, _)) => last.clone(),
                None => continue,
            }
        } else {
            String::from_utf8_lossy(name).into()
        };
        attributes.push((name, tag, value.to_vec()));
    }
    Some(Response { status, attributes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_is_ipp_1_1_with_its_attributes() {
        let request = get_printer_attributes("ipp://10.0.0.5:631/ipp/print", 7, &IDENTITY);
        assert_eq!(&request[..8], &[1, 1, 0, 0x0b, 0, 0, 0, 7]);
        assert_eq!(request[8], OPERATION_ATTRIBUTES);
        assert_eq!(*request.last().unwrap(), END_OF_ATTRIBUTES);
        let text = String::from_utf8_lossy(&request);
        for wanted in [
            "attributes-charset",
            "utf-8",
            "printer-uri",
            "ipp://10.0.0.5:631/ipp/print",
        ] {
            assert!(text.contains(wanted), "{wanted} missing");
        }
        for name in IDENTITY {
            assert!(text.contains(name), "{name} missing");
        }
    }

    #[test]
    fn a_response_gives_its_first_values() {
        let mut body = vec![2, 0, 0, 0, 0, 0, 0, 7, OPERATION_ATTRIBUTES];
        attribute(&mut body, CHARSET, "attributes-charset", b"utf-8");
        body.push(0x04);
        attribute(&mut body, 0x41, "printer-name", b"Office");
        attribute(&mut body, 0x41, "", b"second value");
        attribute(
            &mut body,
            0x41,
            "printer-device-id",
            b"MFG:HP;MDL:OfficeJet Pro 9010;",
        );
        attribute(&mut body, URI, "printer-uuid", b"urn:uuid:1234");
        body.push(END_OF_ATTRIBUTES);
        let response = parse(&body).unwrap();
        assert!(response.ok());
        assert_eq!(response.text("printer-name").as_deref(), Some("Office"));
        assert_eq!(
            response.text("printer-device-id").as_deref(),
            Some("MFG:HP;MDL:OfficeJet Pro 9010;")
        );
        assert_eq!(
            response.text("printer-uuid").as_deref(),
            Some("urn:uuid:1234")
        );
        assert_eq!(response.text("printer-make-and-model"), None);
    }

    #[test]
    fn a_response_gives_all_its_uris() {
        let mut body = vec![2, 0, 0, 0, 0, 0, 0, 7, 0x04];
        attribute(&mut body, URI, "printer-icons", b"http://p/48.png");
        attribute(&mut body, URI, "", b"http://p/128.png");
        attribute(&mut body, 0x41, "printer-name", b"http://p/not-a-uri");
        attribute(
            &mut body,
            URI,
            "printer-strings-uri",
            b"http://p/en.strings",
        );
        body.push(END_OF_ATTRIBUTES);
        let response = parse(&body).unwrap();
        assert_eq!(
            response.uris("printer-icons"),
            vec!["http://p/48.png", "http://p/128.png"]
        );
        assert_eq!(
            response.uris("printer-strings-uri"),
            vec!["http://p/en.strings"]
        );
        assert!(response.uris("printer-name").is_empty());
    }

    #[test]
    fn texts_with_their_language_and_missing_values_read_as_such() {
        let mut body = vec![2, 0, 0, 0, 0, 0, 0, 7, 0x04];
        let mut named = Vec::new();
        named.extend(2u16.to_be_bytes());
        named.extend(b"fr");
        named.extend(7u16.to_be_bytes());
        named.extend(b"Bureau ");
        attribute(&mut body, NAME_WITH_LANGUAGE, "printer-name", &named);
        // no-value
        attribute(&mut body, 0x13, "printer-make-and-model", b"");
        body.push(END_OF_ATTRIBUTES);
        let response = parse(&body).unwrap();
        assert_eq!(response.text("printer-name").as_deref(), Some("Bureau "));
        assert_eq!(response.text("printer-make-and-model"), None);
        // Cut short: no text.
        let mut body = vec![2, 0, 0, 0, 0, 0, 0, 7, 0x04];
        attribute(&mut body, TEXT_WITH_LANGUAGE, "printer-info", &named[..6]);
        body.push(END_OF_ATTRIBUTES);
        assert_eq!(parse(&body).unwrap().text("printer-info"), None);
    }

    #[test]
    fn values_share_their_attribute_s_name() {
        let long = "n".repeat(60_000);
        let mut body = vec![2, 0, 0, 0, 0, 0, 0, 7, 0x04];
        attribute(&mut body, KEYWORD, &long, b"a");
        for _ in 0..1000 {
            attribute(&mut body, KEYWORD, "", b"b");
        }
        body.push(END_OF_ATTRIBUTES);
        let response = parse(&body).unwrap();
        assert_eq!(response.attributes.len(), 1001);
        let first = &response.attributes[0].0;
        assert!(
            response
                .attributes
                .iter()
                .all(|(name, _, _)| std::sync::Arc::ptr_eq(name, first))
        );
    }

    #[test]
    fn errors_and_truncations_read_as_such() {
        let body = [2, 0, 0x04, 0x00, 0, 0, 0, 1, END_OF_ATTRIBUTES];
        assert!(!parse(&body).unwrap().ok());
        assert_eq!(parse(&[2, 0, 0, 0, 0, 0, 0, 1, 0x01, 0x41, 0, 9]), None);
        assert_eq!(parse(&[2, 0]), None);
    }
}
