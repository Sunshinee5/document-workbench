//! 保存后必须 reload 才能二次编辑同一对象（真实用户缺陷回归）。
//!
//! 根因：`commit()` 只更新 TextObject.unicode，不更新 glyphs；Save 后磁盘字节已变，
//! 但 ObjectEditingService 的对象树仍是旧字形。二次编辑时 `locate_text_operator`
//! 用旧 glyph 匹配新字节会失配并回退到「第一个 Tj」，同页多文本对象时改错对象，
//! 表现为「保存成功但页面不变 / 二次编辑卡住」。
//!
//! 自包含合成 PDF：一页两个 Tj（页眉 ABCD + 准考证号 WXYZ）。
//! 第一次编辑 WXYZ→ZYXW 并保存 → reload → 第二次编辑同一对象 ZYXW→XWYZ → 保存。
//! 断言：页眉 ABCD 全程不变，第二个 Tj 两次都按目标正确写回。

use std::path::Path;

use dw_core::content::{PdfOperand, PdfOperator};
use dw_core::document::{DocumentKind, DocumentState, PageLayout};
use dw_core::driver::ISave;
use dw_core::eventbus::EventBus;
use dw_core::session::Session;
use dw_pdf::content_rewrite::decode_operators;
use dw_pdf::editing_service::ObjectEditingService;
use dw_pdf::object_tree_view::project_object_tree;
use dw_pdf::save::PdfSaver;
use lopdf::{dictionary, Document as Pdf, Object, Stream};

const PAGE_W: f64 = 595.0;
const PAGE_H: f64 = 842.0;

fn write_two_text_pdf(path: &Path) {
    let mut pdf = Pdf::with_version("1.5");
    let pages_id = pdf.new_object_id();
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
/CMapName /DwReedit def\n/CMapType 2 def\n\
1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
8 beginbfchar\n<0041> <0041>\n<0042> <0042>\n<0043> <0043>\n<0044> <0044>\n\
<0057> <0057>\n<0058> <0058>\n<0059> <0059>\n<005A> <005A>\nendbfchar\n\
endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n%",
    );
    cmap.push_str(&"padding-for-compression ".repeat(24));
    cmap.push('\n');
    let mut cmap_stream = Stream::new(dictionary! {}, cmap.into_bytes());
    cmap_stream.compress().unwrap();
    let cmap_id = pdf.add_object(cmap_stream);
    let font_id = pdf.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "DwReedit",
        "Encoding" => "Identity-H", "ToUnicode" => cmap_id,
    });
    let resources_id = pdf.add_object(dictionary! { "Font" => dictionary! { "F1" => font_id } });
    let content = b"BT /F1 12 Tf 72 760 Td <0041004200430044> Tj ET \
BT /F1 12 Tf 72 700 Td <005700580059005A> Tj ET".to_vec();
    let content_id = pdf.add_object(Stream::new(dictionary! {}, content));
    let page_id = pdf.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages_id, "Contents" => content_id,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), PAGE_W.into(), PAGE_H.into()],
    });
    pdf.objects.insert(pages_id, Object::Dictionary(dictionary! {
        "Type" => "Pages", "Kids" => vec![Object::Reference(page_id)], "Count" => 1_i64,
    }));
    let catalog_id = pdf.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    pdf.trailer.set("Root", catalog_id);
    pdf.save(path).unwrap();
}

fn text_bytes(ops: &[PdfOperator], index: usize) -> Vec<u8> {
    match &ops[index].operands[0] {
        PdfOperand::String(bytes) => bytes.clone(),
        other => panic!("Tj 操作数应为字符串: {:?}", other),
    }
}

fn disk_tj_bytes(path: &Path) -> (Vec<u8>, Vec<u8>) {
    let pdf = lopdf::Document::load(path).unwrap();
    let pages = pdf.get_pages();
    let page_xref = pages[&1];
    let page_obj = pdf.get_object(page_xref).unwrap();
    let contents = page_obj.as_dict().unwrap().get(b"Contents").unwrap();
    let sid = contents.as_reference().unwrap();
    let raw = pdf
        .get_object(sid)
        .unwrap()
        .as_stream()
        .unwrap()
        .get_plain_content()
        .unwrap();
    let ops = decode_operators(&raw).unwrap();
    let tjs: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| op.name == "Tj")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(tjs.len(), 2, "应保留两个 Tj");
    (text_bytes(&ops, tjs[0]), text_bytes(&ops, tjs[1]))
}

#[test]
fn save_then_reload_allows_reedit_same_object() {
    let path = std::env::temp_dir().join("dw-reload-before-reedit.pdf");
    write_two_text_pdf(&path);

    let mut session = Session::create();
    let id = session.documents.create(
        DocumentKind::Pdf,
        DocumentKind::Pdf.declared_capabilities(),
    );
    assert_eq!(id, dw_core::document::DocumentId(1));
    {
        let d = session.documents.get(id).unwrap();
        d.set_source_path(&path);
        d.initialize_page_layout(PageLayout::from_count(1));
        d.set_state(DocumentState::Editing);
    }
    let mut events = EventBus::new();
    let mut service = ObjectEditingService::new();
    service.open(&mut session, id, &mut events).unwrap();

    // 第一次编辑：靠下对象 WXYZ → ZYXW。
    {
        let info = project_object_tree(id.0, session.documents.get(id).unwrap()).unwrap();
        let nodes: Vec<_> = info.pages[0]
            .objects
            .iter()
            .filter(|node| node.kind == "Text")
            .collect();
        let target = nodes
            .iter()
            .min_by(|a, b| a.bbox[1].partial_cmp(&b.bbox[1]).unwrap())
            .unwrap();
        let oid = target.object_id;
        let bbox = target.bbox;
        let hit = service
            .hit_test(
                1,
                bbox[0] + bbox[2] / 2.0,
                PAGE_H - (bbox[1] + bbox[3] / 2.0),
                PAGE_W,
                0,
            )
            .expect("命中文本");
        assert_eq!(hit.object_id, oid);
        let original = service.inspector(oid).unwrap().text.unwrap().unicode.unwrap();
        assert_eq!(original, "WXYZ");
        service
            .select(&mut session, &mut events, 1, oid, false, false, false)
            .unwrap();
        let d = session.documents.get(id).unwrap();
        service
            .begin_edit(&session, d, &mut events, oid, original)
            .unwrap();
        service
            .commit(&session, d, &mut events, Some("ZYXW".to_string()))
            .unwrap();
        PdfSaver::new().save(d, &path, true).unwrap();
    }

    // 保存成功后 IPC 必须 reload（本测试模拟 IPC 的这一步）。
    {
        let d = session.documents.get(id).unwrap();
        service.reload(d).unwrap();
    }

    // 第二次编辑：同一对象 ZYXW → XWYZ；旧字形匹配会失配并回退到第一个 Tj。
    {
        let d = session.documents.get(id).unwrap();
        let info = project_object_tree(id.0, d).unwrap();
        let nodes: Vec<_> = info.pages[0]
            .objects
            .iter()
            .filter(|node| node.kind == "Text")
            .collect();
        let target = nodes
            .iter()
            .min_by(|a, b| a.bbox[1].partial_cmp(&b.bbox[1]).unwrap())
            .unwrap();
        let oid = target.object_id;
        let bbox = target.bbox;
        let hit = service
            .hit_test(
                1,
                bbox[0] + bbox[2] / 2.0,
                PAGE_H - (bbox[1] + bbox[3] / 2.0),
                PAGE_W,
                0,
            )
            .expect("命中文本");
        assert_eq!(hit.object_id, oid);
        let original = service.inspector(oid).unwrap().text.unwrap().unicode.unwrap();
        assert_eq!(original, "ZYXW", "reload 后应读到磁盘新文字");
        service
            .select(&mut session, &mut events, 1, oid, false, false, false)
            .unwrap();
        let d = session.documents.get(id).unwrap();
        service
            .begin_edit(&session, d, &mut events, oid, original)
            .unwrap();
        service
            .commit(&session, d, &mut events, Some("XWYZ".to_string()))
            .unwrap();
        PdfSaver::new().save(d, &path, true).unwrap();
    }

    let (first, second) = disk_tj_bytes(&path);
    assert_eq!(
        first,
        vec![0x00, 0x41, 0x00, 0x42, 0x00, 0x43, 0x00, 0x44],
        "页眉 ABCD 全程不得被误改"
    );
    assert_eq!(
        second,
        vec![0x00, 0x58, 0x00, 0x57, 0x00, 0x59, 0x00, 0x5A],
        "第二个 Tj 应写成 XWYZ 的双字节字形码"
    );

    let _ = std::fs::remove_file(&path);
}
