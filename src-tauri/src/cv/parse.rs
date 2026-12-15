//! PDF / DOCX → text + page count + section headings, byte-in text-out.
//! Key: `parse` — dispatch on `DocKind` to `parse_pdf` / `parse_docx`.
//! Key: `detect_kind` — file-extension → `DocKind`.
//! Key: `docx_xml_to_text` — WordprocessingML body → plain text.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Read};

use quick_xml::XmlVersion;

use super::sections::detect_sections;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    Pdf,
    Docx,
}

#[derive(Debug, Clone)]
pub struct ParsedDocument {
    /// Compatibility text for existing prompts, including recovered destinations.
    pub text: String,
    /// Document body without appended destinations.
    pub body_text: String,
    pub metadata: BTreeMap<String, String>,
    pub page_count: Option<u32>,
    pub sections: Vec<String>,
    pub urls: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("pdf parse failed: {0}")]
    Pdf(String),
    #[error("docx parse failed: {0}")]
    Docx(String),
}

pub fn detect_kind(file_name: &str) -> Option<DocKind> {
    let ext = file_name.rsplit('.').next()?.to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => Some(DocKind::Pdf),
        "docx" => Some(DocKind::Docx),
        _ => None,
    }
}

pub fn parse(kind: DocKind, bytes: &[u8]) -> Result<ParsedDocument, ParseError> {
    match kind {
        DocKind::Pdf => parse_pdf(bytes),
        DocKind::Docx => parse_docx(bytes),
    }
}

impl ParsedDocument {
    pub fn organized_output(&self) -> serde_json::Value {
        let headings: HashSet<_> = self.sections.iter().map(|s| s.to_lowercase()).collect();
        let mut groups = Vec::new();
        let mut heading = None;
        let mut body = Vec::new();
        for line in self.body_text.lines() {
            if headings.contains(&line.trim().trim_end_matches(':').to_lowercase()) {
                if heading.is_some() || body.iter().any(|line: &&str| !line.trim().is_empty()) {
                    groups.push(
                        serde_json::json!({"heading": heading, "text": body.join("\n").trim()}),
                    );
                }
                heading = Some(line.trim());
                body.clear();
            } else {
                body.push(line);
            }
        }
        if heading.is_some() || !body.is_empty() {
            groups.push(serde_json::json!({"heading": heading, "text": body.join("\n").trim()}));
        }
        serde_json::json!({
            "document": {"page_count": self.page_count, "metadata": self.metadata},
            "links": self.urls,
            "content": groups,
        })
    }
}

const PDF_METADATA: &[(&[u8], &str)] = &[
    (b"Title", "title"),
    (b"Author", "author"),
    (b"Subject", "subject"),
    (b"Keywords", "keywords"),
    (b"Category", "category"),
    (b"Description", "description"),
    (b"Creator", "creator"),
    (b"Producer", "producer"),
    (b"CreationDate", "created"),
    (b"ModDate", "modified"),
];

fn pdf_metadata(document: &lopdf::Document) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    if let Ok(info) = document
        .trailer
        .get_deref(b"Info", document)
        .and_then(lopdf::Object::as_dict)
    {
        for (key, name) in PDF_METADATA {
            if let Some(value) = info
                .get_deref(key, document)
                .ok()
                .and_then(|v| lopdf::decode_text_string(v).ok())
                .filter(|v| !v.trim().is_empty())
            {
                fields.insert((*name).to_string(), value);
            }
        }
    }
    if let Ok(language) = document
        .catalog()
        .and_then(|catalog| catalog.get_deref(b"Lang", document))
        .and_then(lopdf::decode_text_string)
    {
        fields.insert("language".into(), language);
    }
    fields
}

fn docx_metadata(xml: &str) -> BTreeMap<String, String> {
    use quick_xml::{events::Event, Reader};
    let mut reader = Reader::from_str(xml);
    let mut fields = BTreeMap::new();
    while let Ok(event) = reader.read_event() {
        match event {
            Event::Start(element) => {
                let name = match element.local_name().as_ref() {
                    b"title" => "title",
                    b"creator" => "author",
                    b"subject" => "subject",
                    b"keywords" => "keywords",
                    b"language" => "language",
                    b"created" => "created",
                    b"modified" => "modified",
                    b"description" => "description",
                    b"category" => "category",
                    _ => continue,
                };
                if let Ok(raw) = reader
                    .read_text(element.name())
                    .and_then(|raw| raw.decode().map_err(Into::into))
                {
                    if let Ok(value) = quick_xml::escape::unescape(&raw) {
                        if !value.trim().is_empty() {
                            fields.insert(name.to_owned(), value.into_owned());
                        }
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    fields
}

fn parse_pdf(bytes: &[u8]) -> Result<ParsedDocument, ParseError> {
    let text = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(bytes))
        .map_err(|_| ParseError::Pdf("panicked while extracting text".into()))?
        .map_err(|e| ParseError::Pdf(e.to_string()))?;

    let (page_count, embedded, metadata) = std::panic::catch_unwind(|| {
        let document = lopdf::Document::load_mem(bytes).ok()?;
        Some((
            document.get_pages().len() as u32,
            pdf_urls(&document),
            pdf_metadata(&document),
        ))
    })
    .ok()
    .flatten()
    .map_or(
        (None, Vec::new(), BTreeMap::new()),
        |(count, urls, metadata)| (Some(count), urls, metadata),
    );

    let mut parsed = parsed_document(text, page_count, embedded);
    parsed.metadata = metadata;
    Ok(parsed)
}

fn pdf_urls(document: &lopdf::Document) -> Vec<String> {
    document
        .get_pages()
        .values()
        .filter_map(|page| document.get_page_annotations(*page).ok())
        .flatten()
        .filter_map(|annotation| {
            if annotation.get(b"Subtype").ok()?.as_name().ok()? != b"Link" {
                return None;
            }
            let action = annotation.get_deref(b"A", document).ok()?.as_dict().ok()?;
            if action.get(b"S").ok()?.as_name().ok()? != b"URI" {
                return None;
            }
            decode_pdf_uri(action.get_deref(b"URI", document).ok()?.as_str().ok()?)
        })
        .collect()
}

fn decode_pdf_uri(bytes: &[u8]) -> Option<String> {
    if !bytes.starts_with(&[0xfe, 0xff]) && !bytes.starts_with(&[0xff, 0xfe]) {
        if let Ok(uri) = std::str::from_utf8(bytes) {
            return Some(uri.to_owned());
        }
    }
    lopdf::decode_text_string(&lopdf::Object::string_literal(bytes)).ok()
}

fn http_url(value: &str) -> Option<String> {
    let value = value.trim();
    if value.chars().any(char::is_whitespace) {
        return None;
    }
    let parsed = reqwest::Url::parse(value).ok()?;
    (matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none())
    .then(|| parsed.to_string())
}

fn parsed_document(
    mut text: String,
    page_count: Option<u32>,
    embedded: Vec<String>,
) -> ParsedDocument {
    let sections = detect_sections(&text);
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    let mut missing = Vec::new();
    for token in text.split_whitespace() {
        if let Some(url) = http_url(token.trim_matches(['(', ')', '<', '>', '[', ']', ',', ';'])) {
            if seen.insert(url.clone()) {
                urls.push(url);
            }
        }
    }
    for url in embedded.iter().filter_map(|url| http_url(url)) {
        if seen.insert(url.clone()) {
            missing.push(url.clone());
            urls.push(url);
        }
    }
    // Existing consumers (rewrite prompts, project recovery and persisted text)
    // can use recovered URLs without a schema change or a second parsing path.
    let body_text = text.clone();
    if !missing.is_empty() {
        text.push_str("\n\n");
        text.push_str(&missing.join("\n"));
        text.push('\n');
    }
    ParsedDocument {
        body_text,
        metadata: BTreeMap::new(),
        text,
        page_count,
        sections,
        urls,
    }
}

fn parse_docx(bytes: &[u8]) -> Result<ParsedDocument, ParseError> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| ParseError::Docx(e.to_string()))?;
    let mut xml = String::new();
    archive
        .by_name("word/document.xml")
        .map_err(|e| ParseError::Docx(format!("word/document.xml: {e}")))?
        .read_to_string(&mut xml)
        .map_err(|e| ParseError::Docx(e.to_string()))?;

    let mut relationships = String::new();
    if let Ok(mut part) = archive.by_name("word/_rels/document.xml.rels") {
        part.read_to_string(&mut relationships)
            .map_err(|e| ParseError::Docx(e.to_string()))?;
    }
    let relationships = docx_relationships(&relationships);
    let (text, urls) = docx_content(&xml, &relationships).map_err(ParseError::Docx)?;
    let (body, _) = docx_content(&xml, &HashMap::new()).map_err(ParseError::Docx)?;
    let mut parsed = parsed_document(text, None, urls);
    parsed.body_text = body;
    if let Ok(mut part) = archive.by_name("docProps/core.xml") {
        let mut properties = String::new();
        if part.read_to_string(&mut properties).is_ok() {
            parsed.metadata = docx_metadata(&properties);
        }
    }
    // Keep hyperlink targets available to the existing rewriter without
    // duplicating them in the structured body.
    Ok(parsed)
}

fn docx_relationships(xml: &str) -> HashMap<String, String> {
    use quick_xml::{events::Event, Reader};
    let mut reader = Reader::from_str(xml);
    let mut links = HashMap::new();
    while let Ok(event) = reader.read_event() {
        match event {
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == b"Relationship" => {
                let attributes: HashMap<_, _> = e
                    .attributes()
                    .flatten()
                    .filter_map(|a| {
                        Some((
                            a.key.as_ref().to_vec(),
                            a.decoded_and_normalized_value(
                                XmlVersion::Implicit1_0,
                                reader.decoder(),
                            )
                            .ok()?
                            .into_owned(),
                        ))
                    })
                    .collect();
                let attr = |name: &[u8]| attributes.get(name).map(String::as_str);
                if attr(b"TargetMode") == Some("External")
                    && attr(b"Type").is_some_and(|kind| kind.ends_with("/hyperlink"))
                {
                    if let (Some(id), Some(url)) = (attr(b"Id"), attr(b"Target").and_then(http_url))
                    {
                        links.insert(id.to_string(), url);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    links
}

#[cfg(test)]
fn docx_xml_to_text(xml: &str) -> Result<String, String> {
    docx_content(xml, &HashMap::new()).map(|(text, _)| text)
}

fn docx_content(
    xml: &str,
    relationships: &HashMap<String, String>,
) -> Result<(String, Vec<String>), String> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_str(xml);
    let mut out = String::new();
    let mut in_text = false;
    let mut urls = Vec::new();
    let mut hyperlink = None;
    let mut cell_depth: usize = 0;
    loop {
        match reader.read_event().map_err(|e| e.to_string())? {
            Event::Start(e) if e.local_name().as_ref() == b"hyperlink" => {
                hyperlink = e
                    .attributes()
                    .flatten()
                    .find(|attr| attr.key.local_name().as_ref() == b"id")
                    .and_then(|attr| {
                        attr.decoded_and_normalized_value(XmlVersion::Implicit1_0, reader.decoder())
                            .ok()
                    })
                    .and_then(|id| relationships.get(id.as_ref()))
                    .map(|url| (out.len(), url));
            }
            Event::End(e) if e.local_name().as_ref() == b"hyperlink" => {
                if let Some((start, url)) = hyperlink.take() {
                    if !out[start..].contains(url) {
                        out.push_str(" (");
                        out.push_str(url);
                        out.push(')');
                    }
                    urls.push(url.clone());
                }
            }
            Event::Start(e) if e.local_name().as_ref() == b"t" => in_text = true,
            Event::End(e) if e.local_name().as_ref() == b"t" => in_text = false,
            Event::Start(e) if e.local_name().as_ref() == b"tc" => cell_depth += 1,
            Event::End(e) if e.local_name().as_ref() == b"tc" => {
                cell_depth = cell_depth.saturating_sub(1);
            }
            Event::End(e) if e.local_name().as_ref() == b"tr" => {
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push('\n');
            }
            Event::End(e) if e.local_name().as_ref() == b"p" => {
                out.push(if cell_depth > 0 { ' ' } else { '\n' });
            }
            Event::Empty(e) if e.local_name().as_ref() == b"br" => out.push('\n'),
            Event::Empty(e) if e.local_name().as_ref() == b"tab" => out.push('\t'),
            Event::Text(t) if in_text => {
                let decoded = t.decode().map_err(|e| e.to_string())?;
                out.push_str(&decoded);
            }
            Event::GeneralRef(reference) if in_text => {
                if let Some(character) = reference.resolve_char_ref().map_err(|e| e.to_string())? {
                    out.push(character);
                } else {
                    let name = reference.decode().map_err(|e| e.to_string())?;
                    let value = quick_xml::escape::resolve_predefined_entity(&name)
                        .ok_or_else(|| format!("unsupported XML entity: {name}"))?;
                    out.push_str(value);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok((out, urls))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    #[test]
    fn keeps_table_rows_in_reading_order() {
        let xml = r#"<w:body><w:p><w:r><w:t>Education</w:t></w:r></w:p>
          <w:tbl><w:tr><w:tc><w:p><w:r><w:t>FIAP</w:t></w:r></w:p></w:tc>
          <w:tc><w:p><w:r><w:t>In progress</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
          <w:p><w:r><w:t>Skills</w:t></w:r></w:p></w:body>"#;
        let text = docx_xml_to_text(xml).unwrap();
        assert_eq!(text, "Education\nFIAP In progress\nSkills\n");
        assert_eq!(detect_sections(&text), ["Education", "Skills"]);
    }

    #[test]
    fn returns_pdf_info_and_docx_properties_with_unicode() {
        let mut pdf =
            lopdf::Document::load_mem(include_bytes!("../../tests/fixtures/sample.pdf")).unwrap();
        let info = pdf.add_object(dictionary! {
            "Title" => lopdf::text_string("Currículo"),
            "Author" => lopdf::text_string("João"),
            "Category" => lopdf::text_string("CV"),
            "Description" => lopdf::text_string("Experiência em C# — São Paulo"),
        });
        pdf.trailer.set("Info", lopdf::Object::Reference(info));
        let metadata = pdf_metadata(&pdf);
        assert_eq!(metadata["author"], "João");
        assert_eq!(metadata["category"], "CV");
        assert_eq!(metadata["description"], "Experiência em C# — São Paulo");
        let metadata = docx_metadata(
            r#"<cp:coreProperties><dc:title>João &amp; Projetos</dc:title><dc:creator>João</dc:creator><dc:language>pt-BR</dc:language><cp:category>CV</cp:category><dc:description>Dados &amp; automação</dc:description></cp:coreProperties>"#,
        );
        assert_eq!(metadata["title"], "João & Projetos");
        assert_eq!(metadata["language"], "pt-BR");
        assert_eq!(metadata["category"], "CV");
        assert_eq!(metadata["description"], "Dados & automação");
    }

    #[test]
    fn organized_output_keeps_recovered_urls_outside_the_body() {
        let parsed = parsed_document(
            "Candidate\nExperience\nBuilt software.\nSkills\nRust\n".into(),
            Some(1),
            vec!["https://example.com/work".into()],
        );
        let report = parsed.organized_output();
        assert_eq!(report["content"][1]["heading"], "Experience");
        assert_eq!(report["content"][1]["text"], "Built software.");
        assert_eq!(report["links"][0], "https://example.com/work");
        assert!(parsed.text.contains("https://example.com/work"));
        assert!(!parsed.body_text.contains("https://example.com/work"));
    }

    #[test]
    fn recovers_only_referenced_external_docx_links() {
        let relationships = docx_relationships(
            r#"<Relationships>
          <Relationship Id="rId1" Type="example/hyperlink" TargetMode="External" Target="https://example.com/a?x=1&amp;y=2"/>
          <Relationship Id="rId2" Type="example/hyperlink" TargetMode="External" Target="https://example.com/unused"/>
          <Relationship Id="rId3" Type="example/hyperlink" TargetMode="External" Target="file:///tmp/private"/>
        </Relationships>"#,
        );
        let (text, urls) = docx_content(
            r#"<w:p><w:hyperlink r:id="rId1"><w:r><w:t>Portfolio</w:t></w:r></w:hyperlink></w:p>"#,
            &relationships,
        )
        .unwrap();
        let doc = parsed_document(text, None, urls);
        assert_eq!(doc.urls, ["https://example.com/a?x=1&y=2"]);
        assert_eq!(doc.text, "Portfolio (https://example.com/a?x=1&y=2)\n");
    }

    #[test]
    fn extracts_pdf_uri_actions_and_deduplicates_visible_links() {
        let mut pdf =
            lopdf::Document::load_mem(include_bytes!("../../tests/fixtures/sample.pdf")).unwrap();
        let page = pdf.get_pages()[&1];
        let link = pdf.add_object(lopdf::dictionary! {
            "Subtype" => "Link",
            "A" => lopdf::dictionary! { "S" => "URI", "URI" => lopdf::Object::string_literal("https://example.com/project") },
        });
        pdf.get_object_mut(page)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("Annots", vec![lopdf::Object::Reference(link)]);
        let urls = pdf_urls(&pdf);
        let doc = parsed_document("https://example.com/project".into(), Some(2), urls);
        assert_eq!(doc.urls, ["https://example.com/project"]);
        assert_eq!(doc.text, "https://example.com/project");
    }

    #[test]
    fn detect_kind_is_case_insensitive() {
        assert_eq!(detect_kind("resume.pdf"), Some(DocKind::Pdf));
        assert_eq!(detect_kind("Resume.PDF"), Some(DocKind::Pdf));
        assert_eq!(detect_kind("cv.docx"), Some(DocKind::Docx));
        assert_eq!(detect_kind("cv.DocX"), Some(DocKind::Docx));
    }

    #[test]
    fn detect_kind_rejects_unknown_and_extensionless() {
        assert_eq!(detect_kind("notes.txt"), None);
        assert_eq!(detect_kind("archive.tar.gz"), None);
        assert_eq!(detect_kind("noext"), None);
    }

    #[test]
    fn parses_pdf_fixture() {
        let bytes = include_bytes!("../../tests/fixtures/sample.pdf");
        let doc = parse(DocKind::Pdf, bytes).expect("pdf fixture parses");
        assert!(!doc.text.is_empty(), "extracted text should be non-empty");
        assert!(doc.text.contains("EXPERIENCE"), "text: {}", doc.text);
        assert_eq!(doc.page_count, Some(2), "fixture is a 2-page PDF");
        assert!(
            doc.sections.contains(&"Skills".to_string()),
            "sections: {:?}",
            doc.sections
        );
    }

    #[test]
    fn parses_docx_fixture() {
        let bytes = include_bytes!("../../tests/fixtures/sample.docx");
        let doc = parse(DocKind::Docx, bytes).expect("docx fixture parses");
        assert!(doc.text.contains("Rust"), "text: {}", doc.text);
        assert_eq!(doc.page_count, None, "DOCX has no derivable page count");
        assert!(
            doc.sections.contains(&"Summary".to_string())
                && doc.sections.contains(&"Skills".to_string()),
            "sections: {:?}",
            doc.sections
        );
    }

    #[test]
    fn docx_xml_to_text_extracts_runs_and_breaks_paragraphs() {
        let xml = r#"<?xml version="1.0"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:body>
<w:p><w:r><w:t>SUMMARY</w:t></w:r></w:p>
<w:p><w:r><w:t>Hello </w:t></w:r><w:r><w:t>world</w:t></w:r></w:p>
</w:body></w:document>"#;
        let text = docx_xml_to_text(xml).unwrap();
        assert!(text.contains("SUMMARY"));
        assert!(text.contains("Hello world"));
        assert!(text.contains("SUMMARY\n"));
    }
}
