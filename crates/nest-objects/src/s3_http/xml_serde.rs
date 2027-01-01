//! Clean-room S3 REST XML codecs for error responses, `ListObjectsV2`,
//! multipart upload lifecycles, and `ARCHIVE` restore requests.

use crate::error::{ObjectError, Result};

/// Escapes special XML characters in text nodes.
#[must_use]
pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Renders a standard S3 XML `<Error>` document.
#[must_use]
pub fn render_error_xml(code: &str, message: &str, resource: &str, request_id: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<Error>\
<Code>{}</Code>\
<Message>{}</Message>\
<Resource>{}</Resource>\
<RequestId>{}</RequestId>\
</Error>",
        xml_escape(code),
        xml_escape(message),
        xml_escape(resource),
        xml_escape(request_id)
    )
}

/// One object entry in an S3 `ListObjectsV2` XML response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListObjectEntry {
    /// Object key.
    pub key: String,
    /// RFC 3339 UTC last-modified timestamp.
    pub last_modified: String,
    /// Quoted or unquoted ETag string.
    pub etag: String,
    /// Plaintext byte length.
    pub size: u64,
    /// Storage class (`STANDARD` or `ARCHIVE`).
    pub storage_class: String,
}

/// Renders a `ListBucketResult` XML response for S3 `ListObjectsV2`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn render_list_objects_v2_xml(
    bucket: &str,
    prefix: &str,
    delimiter: &str,
    max_keys: u32,
    is_truncated: bool,
    next_continuation_token: Option<&str>,
    contents: &[ListObjectEntry],
    common_prefixes: &[String],
) -> String {
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
<Name>{}</Name>\
<Prefix>{}</Prefix>\
<KeyCount>{}</KeyCount>\
<MaxKeys>{}</MaxKeys>\
<IsTruncated>{}</IsTruncated>",
        xml_escape(bucket),
        xml_escape(prefix),
        contents.len() + common_prefixes.len(),
        max_keys,
        is_truncated,
    );
    if !delimiter.is_empty() {
        xml.push_str(&format!("<Delimiter>{}</Delimiter>", xml_escape(delimiter)));
    }
    if let Some(tok) = next_continuation_token {
        xml.push_str(&format!(
            "<NextContinuationToken>{}</NextContinuationToken>",
            xml_escape(tok)
        ));
    }
    for entry in contents {
        let etag = if entry.etag.starts_with('"') {
            entry.etag.clone()
        } else {
            format!("\"{}\"", entry.etag)
        };
        xml.push_str(&format!(
            "<Contents>\
<Key>{}</Key>\
<LastModified>{}</LastModified>\
<ETag>{}</ETag>\
<Size>{}</Size>\
<StorageClass>{}</StorageClass>\
</Contents>",
            xml_escape(&entry.key),
            xml_escape(&entry.last_modified),
            xml_escape(&etag),
            entry.size,
            xml_escape(&entry.storage_class),
        ));
    }
    for cp in common_prefixes {
        xml.push_str(&format!(
            "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>",
            xml_escape(cp)
        ));
    }
    xml.push_str("</ListBucketResult>");
    xml
}

/// Renders an `InitiateMultipartUploadResult` XML document.
#[must_use]
pub fn render_initiate_multipart_xml(bucket: &str, key: &str, upload_id: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
<Bucket>{}</Bucket>\
<Key>{}</Key>\
<UploadId>{}</UploadId>\
</InitiateMultipartUploadResult>",
        xml_escape(bucket),
        xml_escape(key),
        xml_escape(upload_id)
    )
}

/// Renders a `CompleteMultipartUploadResult` XML document.
#[must_use]
pub fn render_complete_multipart_xml(
    location: &str,
    bucket: &str,
    key: &str,
    etag: &str,
) -> String {
    let quoted = if etag.starts_with('"') {
        etag.to_string()
    } else {
        format!("\"{etag}\"")
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<CompleteMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
<Location>{}</Location>\
<Bucket>{}</Bucket>\
<Key>{}</Key>\
<ETag>{}</ETag>\
</CompleteMultipartUploadResult>",
        xml_escape(location),
        xml_escape(bucket),
        xml_escape(key),
        xml_escape(&quoted)
    )
}

/// Parses an S3 `CompleteMultipartUpload` XML body into ordered `(part_number, etag)` pairs.
pub fn parse_complete_multipart_xml(xml: &str) -> Result<Vec<(u32, String)>> {
    let mut parts = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Part>") {
        let after_start = &rest[start + 6..];
        let end = after_start.find("</Part>").ok_or_else(|| {
            ObjectError::InvalidArgument(
                "unclosed <Part> element in CompleteMultipartUpload".into(),
            )
        })?;
        let block = &after_start[..end];
        let part_num_str = extract_tag(block, "PartNumber").ok_or_else(|| {
            ObjectError::InvalidArgument("missing <PartNumber> inside <Part>".into())
        })?;
        let etag_raw = extract_tag(block, "ETag")
            .ok_or_else(|| ObjectError::InvalidArgument("missing <ETag> inside <Part>".into()))?;
        let part_num = part_num_str.trim().parse::<u32>().map_err(|_| {
            ObjectError::InvalidArgument(format!("invalid PartNumber {part_num_str:?}"))
        })?;
        let unescaped = etag_raw
            .replace("&quot;", "\"")
            .trim()
            .trim_matches('"')
            .to_string();
        parts.push((part_num, unescaped));
        rest = &after_start[end + 7..];
    }
    if parts.is_empty() {
        return Err(ObjectError::InvalidArgument(
            "CompleteMultipartUpload requires at least one <Part>".into(),
        ));
    }
    Ok(parts)
}

/// Parses an S3 `RestoreRequest` XML body and returns `<Days>N</Days>`.
pub fn parse_restore_request_xml(xml: &str) -> Result<u32> {
    let days_str = extract_tag(xml, "Days").ok_or_else(|| {
        ObjectError::InvalidArgument("RestoreRequest missing <Days> element".into())
    })?;
    let days = days_str
        .trim()
        .parse::<u32>()
        .map_err(|_| ObjectError::InvalidArgument(format!("invalid restore Days {days_str:?}")))?;
    if days == 0 {
        return Err(ObjectError::InvalidArgument(
            "restore Days must be >= 1".into(),
        ));
    }
    Ok(days)
}

fn extract_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)?;
    Some(&xml[start..start + end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_and_parses_s3_xml_documents() {
        let err = render_error_xml("PreconditionFailed", "exists <already>", "/b/k", "req-1");
        assert!(err.contains("<Code>PreconditionFailed</Code>"));
        assert!(err.contains("exists &lt;already&gt;"));

        let list = render_list_objects_v2_xml(
            "bucket-1",
            "logs/",
            "/",
            100,
            true,
            Some("tok-2"),
            &[ListObjectEntry {
                key: "logs/a.txt".into(),
                last_modified: "2026-12-24T00:00:00Z".into(),
                etag: "abc".into(),
                size: 12,
                storage_class: "STANDARD".into(),
            }],
            &["logs/sub/".into()],
        );
        assert!(list.contains("<KeyCount>2</KeyCount>"));
        assert!(list.contains("<NextContinuationToken>tok-2</NextContinuationToken>"));

        let init = render_initiate_multipart_xml("b", "k", "u1");
        assert!(init.contains("<UploadId>u1</UploadId>"));
        let comp = render_complete_multipart_xml("/b/k", "b", "k", "etag-1");
        assert!(comp.contains("<ETag>&quot;etag-1&quot;</ETag>"));

        let parsed = parse_complete_multipart_xml(
            "<CompleteMultipartUpload>\
             <Part><PartNumber>1</PartNumber><ETag>&quot;e1&quot;</ETag></Part>\
             <Part><PartNumber>2</PartNumber><ETag>\"e2\"</ETag></Part>\
             </CompleteMultipartUpload>",
        )
        .expect("parse complete");
        assert_eq!(parsed, vec![(1, "e1".into()), (2, "e2".into())]);

        assert_eq!(
            parse_restore_request_xml("<RestoreRequest><Days>7</Days></RestoreRequest>")
                .expect("days"),
            7
        );
        assert!(
            parse_restore_request_xml("<RestoreRequest><Days>0</Days></RestoreRequest>").is_err()
        );
    }
}
