use http::header::CONTENT_DISPOSITION;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rocket::{fs::NamedFile, http::Header};

/// The characters RFC 5987 lets through unencoded in `filename*`, its `attr-char`
const ATTR_CHAR: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

/// A `Content-Disposition` that downloads the response as a file of that name. A header
/// carries only ASCII, so a name with anything else, such as a player's name with an accent,
/// also goes in `filename*` as RFC 6266 has it, and `filename` gets an ASCII stand-in for
/// clients that don't read it.
pub fn attachment(file_name: &str) -> Header<'static> {
    let ascii = String::from_iter(file_name.chars().map(|c| {
        if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' {
            c
        } else {
            '_'
        }
    }));
    let value = if ascii == file_name {
        format!("attachment; filename=\"{file_name}\"")
    } else {
        let encoded = utf8_percent_encode(file_name, ATTR_CHAR);
        format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
    };
    Header::new(CONTENT_DISPOSITION.as_str(), value)
}

#[cfg(test)]
mod tests {
    use super::attachment;

    #[test]
    fn test_an_ascii_file_name_is_given_as_it_is() {
        assert_eq!(
            attachment("Player 1.yaml").value(),
            "attachment; filename=\"Player 1.yaml\""
        );
    }

    #[test]
    fn test_a_file_name_beyond_ascii_is_given_encoded_too() {
        assert_eq!(
            attachment("AP_123_P1_Zoë.apz5").value(),
            "attachment; filename=\"AP_123_P1_Zo_.apz5\"; filename*=UTF-8''AP_123_P1_Zo%C3%AB.apz5"
        );
    }

    #[test]
    fn test_a_quote_cannot_end_the_file_name() {
        assert_eq!(
            attachment("a\"b.yaml").value(),
            "attachment; filename=\"a_b.yaml\"; filename*=UTF-8''a%22b.yaml"
        );
    }
}

#[derive(rocket::Responder)]
#[response(status = 200, content_type = "application/zip")]
pub struct ZipFile<'a> {
    pub content: Vec<u8>,
    pub headers: Header<'a>,
}

#[derive(rocket::Responder)]
pub struct RenamedFile<'a> {
    pub inner: NamedFile,
    pub headers: Header<'a>,
}

#[derive(rocket::Responder)]
#[response(status = 200, content_type = "application/octet-stream")]
pub struct NamedBuf<'a> {
    pub content: Vec<u8>,
    pub headers: Header<'a>,
}
