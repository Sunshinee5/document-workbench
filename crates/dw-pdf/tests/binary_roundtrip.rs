//! 真实内容流回写回归：BDC 字典 + 二进制字形字节必须在 save→reparse 后原样保留。
//!
//! 真实 PDF（考试准考证）的页面有 2880 个 Operator，含大量 `<</MCID n>> BDC`
//! 标记字典和 `<02D6...>` 十六进制字形串。旧编码器把字典写成字面字符串、
//! 把二进制字形写成裸字面串，导致保存后 dw-pdf 自己的逐行解析器把所有文本
//! 判为坏行，对象树与 Selection 全乱（用户现象：保存成功但第二次编辑卡死）。

use std::path::{Path, PathBuf};

use dw_core::document::{DocumentId, DocumentKind, DocumentState, PageLayout};
use dw_core::driver::ISave;
use dw_core::eventbus::EventBus;
use dw_core::object::ObjectKind;
use dw_core::session::Session;
use dw_pdf::editing_service::ObjectEditingService;
use dw_pdf::object_tree_view::project_object_tree;
use dw_pdf::parser::PdfParser;
use dw_pdf::save::PdfSaver;
use lopdf::{dictionary, Document as Pdf, Object, Stream};

const PAGE_W: f64 = 595.0;
const PAGE_H: f64 = 842.0;
const ORIGINAL: &str = "ABCD";
const EDITED: &str = "DCBA";

fn write_pdf(path: &Path) {
    let mut pdf = Pdf::with_version("1.5");
    let pages_id = pdf.new_object_id();
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
/CMapName /DwBinaryRoundTrip def\n/CMapType 2 def\n\
1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
6 beginbfchar\n<0041> <0041>\n<0042> <0042>\n<0043> <0043>\n<0044> <0044>\n\
<0001> <0001>\n<00FF> <00FF>\nendbfchar\nendcmap\nend\nend\n%",
    );
    cmap.push_str(&"padding-for-compression ".repeat(24));
    cmap.push('\n');
    let mut cmap_stream = Stream::new(dictionary! {}, cmap.into_bytes());
    cmap_stream.compress().expect("ToUnicode 可压缩");
    let cmap_id = pdf.add_object(cmap_stream);
    let font_id = pdf.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "DwBinaryRoundTrip",
        "Encoding" => "Identity-H",
        "ToUnicode" => cmap_id,
    });
    let resources_id = pdf.add_object(dictionary! { "Font" => dictionary! { "F1" => font_id } });
    let content_id = pdf.add_object(Stream::new(
        dictionary! {},
        // BDC 字典 + 含 NUL / 高位字节的十六进制串，模拟真实 PDF 内容流。
        b"/Table <</MCID 0>> BDC\nBT /F1 12 Tf 72 720 Td <0041004200430044> Tj ET\n\
BT /F1 12 Tf 72 700 Td <000100FF> Tj ET\nEMC".to_vec(),
    ));
    let page_id = pdf.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), PAGE_W.into(), PAGE_H.into()],
    });
    pdf.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1_i64,
        }),
    );
    let catalog_id = pdf.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    pdf.trailer.set("Root", catalog_id);
    pdf.save(path).expect("样例 PDF 可保存");
}

fn disk_state(path: &Path) -> (String, usize, Vec<u8>) {
    let document = dw_core::document::Document::new(
        DocumentId(88),
        DocumentKind::Pdf,
        DocumentKind::Pdf.declared_capabilities(),
    );
    document.set_source_path(path);
    let result = PdfParser::new().parse(&document).expect("保存后仍可解析");
    let warnings = result.warnings().count();
    let page = result.tree.get_page(dw_core::page::PageId::new(1)).expect("第一页");
    let mut texts = Vec::new();
    let mut binary = Vec::new();
    for object in page.objects.values() {
        if object.kind == ObjectKind::Text {
            if let Some(text) = object.as_text() {
                if text.unicode.as_deref() == Some(EDITED) || text.unicode.as_deref() == Some(ORIGINAL) {
                    texts.push(text.unicode.clone().unwrap_or_default());
                }
                if text.glyphs == vec![1, 255] {
                    binary = text.glyphs.iter().flat_map(|g| (*g as u16).to_be_bytes()).collect();
                }
            }
        }
    }
    (texts.into_iter().next().unwrap_or_default(), warnings, binary)
}

#[test]
fn save_preserves_bdc_dictionary_and_binary_glyphs() {
    let path: PathBuf = std::env::temp_dir().join("dw-binary-roundtrip.pdf");
    write_pdf(&path);

    let mut session = Session::create();
    let id = session.documents.create(
        DocumentKind::Pdf,
        DocumentKind::Pdf.declared_capabilities(),
    );
    {
        let document = session.documents.get(id).expect("文档存在");
        document.set_source_path(&path);
        document.initialize_page_layout(PageLayout::from_count(1));
        document.set_state(DocumentState::Editing);
    }
    let mut events = EventBus::new();
    let mut service = ObjectEditingService::new();
    service.open(&mut session, id, &mut events).expect("编辑服务打开");

    let object_id = {
        let document = session.documents.get(id).expect("文档存在");
        let tree = project_object_tree(id.0, document).expect("对象树可投影");
        tree.pages[0]
            .objects
            .iter()
            .find(|node| node.kind == "Text" && node.unicode.as_deref() == Some(ORIGINAL))
            .map(|node| node.object_id)
            .expect("找到目标文本")
    };
    service
        .select(&mut session, &mut events, 1, object_id, false, false, false)
        .expect("选择成功");
    {
        let document = session.documents.get(id).expect("文档存在");
        service
            .begin_edit(&session, document, &mut events, object_id, ORIGINAL.to_string())
            .expect("进入编辑态");
        service
            .commit(&session, document, &mut events, Some(EDITED.to_string()))
            .expect("提交成功");
        let saver = PdfSaver::new();
        saver.apply_changes(document).expect("应用变更");
        saver.save(document, &path, true).expect("保存成功");
    }

    let (text, warnings, binary) = disk_state(&path);
    assert_eq!(text, EDITED, "保存后磁盘文本必须是新文本");
    assert_eq!(warnings, 0, "BDC 字典与二进制字形不应产生解析告警");
    assert_eq!(binary, vec![0x00, 0x01, 0x00, 0xFF], "二进制字形串必须原样保留");
    let _ = std::fs::remove_file(&path);
}
