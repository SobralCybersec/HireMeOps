//! Export the same PDF/DOCX extraction used by the app as JSON.
#[path = "../src/cv/parse.rs"]
mod parse;
#[path = "../src/cv/sections.rs"]
mod sections;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: parse_resume <PDF or DOCX>")?;
    let kind = parse::detect_kind(&path).ok_or("expected a PDF or DOCX file")?;
    let document = parse::parse(kind, &std::fs::read(path)?)?;
    let result = document.organized_output();
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
