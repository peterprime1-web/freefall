//! Text recognition with the engine built into Windows. It runs on this
//! computer; nothing is uploaded.
use std::path::Path;

use windows::{
    Data::Pdf::{PdfDocument, PdfPageRenderOptions},
    Graphics::Imaging::BitmapDecoder,
    Media::Ocr::OcrEngine,
    Storage::{
        FileAccessMode, StorageFile,
        Streams::{IRandomAccessStream, InMemoryRandomAccessStream},
    },
    core::HSTRING,
};

/// How many pages of a scanned PDF are read.
pub const MAX_PAGES: u32 = 20;
const FAILED: &str = "Windows could not recognise text in this file.";

fn fail(_: windows::core::Error) -> String {
    FAILED.into()
}

fn file(path: &Path) -> Result<StorageFile, String> {
    let path = HSTRING::from(crate::files::access::display(path));
    StorageFile::GetFileFromPathAsync(&path)
        .and_then(|f| f.join())
        .map_err(fail)
}

fn engine() -> Result<OcrEngine, String> {
    OcrEngine::TryCreateFromUserProfileLanguages()
        .map_err(|_| "No Windows language on this computer supports text recognition.".into())
}

fn read(engine: &OcrEngine, stream: &IRandomAccessStream) -> Result<String, String> {
    let decoder = BitmapDecoder::CreateAsync(stream)
        .and_then(|d| d.join())
        .map_err(fail)?;
    let largest = OcrEngine::MaxImageDimension().map_err(fail)?;
    if decoder.PixelWidth().map_err(fail)? > largest || decoder.PixelHeight().map_err(fail)? > largest {
        return Err("The picture is too large for text recognition.".into());
    }
    let bitmap = decoder.GetSoftwareBitmapAsync().and_then(|b| b.join()).map_err(fail)?;
    let result = engine.RecognizeAsync(&bitmap).and_then(|r| r.join()).map_err(fail)?;
    let mut text = String::new();
    for line in result.Lines().map_err(fail)? {
        text.push_str(&line.Text().map_err(fail)?.to_string());
        text.push('\n');
    }
    Ok(text)
}

/// The text in a picture.
pub fn image(path: &Path) -> Result<String, String> {
    let stream = file(path)?
        .OpenAsync(FileAccessMode::Read)
        .and_then(|s| s.join())
        .map_err(fail)?;
    read(&engine()?, &stream)
}

/// The text of each of the first pages of a scanned PDF.
pub fn pdf(path: &Path) -> Result<Vec<String>, String> {
    let document = PdfDocument::LoadFromFileAsync(&file(path)?)
        .and_then(|d| d.join())
        .map_err(fail)?;
    let engine = engine()?;
    let mut pages = Vec::new();
    for index in 0..document.PageCount().map_err(fail)?.min(MAX_PAGES) {
        let page = document.GetPage(index).map_err(fail)?;
        // Twice the page size reads far better; the limit suits the engine.
        let size = page.Size().map_err(fail)?;
        let scale = (2400.0 / size.Width.max(size.Height).max(1.0)).min(2.0);
        let options = PdfPageRenderOptions::new().map_err(fail)?;
        options.SetDestinationWidth((size.Width * scale) as u32).map_err(fail)?;
        let stream = InMemoryRandomAccessStream::new().map_err(fail)?;
        page.RenderWithOptionsToStreamAsync(&stream, &options)
            .and_then(|a| a.join())
            .map_err(fail)?;
        stream.Seek(0).map_err(fail)?;
        pages.push(read(&engine, &windows::core::Interface::cast(&stream).map_err(fail)?)?);
    }
    Ok(pages)
}
