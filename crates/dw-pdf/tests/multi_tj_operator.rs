//! 真实 PDF 根因回归：一页含多个 Tj 时，编辑必须命中目标对象对应的 Tj，
//! 不能误改「第一个 Tj」（真实 PDF 上会把页眉等无关文字改错、保存后整页错乱）。
//!
//! 自包含合成 PDF：一页两个文本对象（页眉 ABCD + 准考证号 WXYZ），各自独立 Tj。
//! 编辑第二个 WXYZ→ZYXW，断言：
//!   1. 保存后第二个 Tj 字节 = ZYXW 的双字节字形码；
//!   2. 第一个 Tj 字节保持 ABCD 不变（这是旧实现「取第一个 Tj」会破坏的）。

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

/// 双页头：8 个字符 A B C D W X Y Z → CID 0x41..0x48。
fn write_two_text_pdf(path: &Path) {
    let mut pdf = Pdf::with_version("1.5");
    let pages_id = pdf.new_object_id();
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
/CMapName /DwMultiTj def\n/CMapType 2 def\n\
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
        "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "DwMultiTj",
        "Encoding" => "Identity-H", "ToUnicode" => cmap_id,
    });
    let resources_id = pdf.add_object(dictionary! { "Font" => dictionary! { "F1" => font_id } });
    // 第一个 Tj = ABCD（页眉），第二个 Tj = WXYZ（准考证号），位置不同。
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

#[test]
fn edit_second_object_does_not_touch_first_tj() {
    let path = std::env::temp_dir().join("dw-multi-tj-operator.pdf");
    write_two_text_pdf(&path);

    let mut session = Session::create();
    let caps = DocumentKind::Pdf.declared_capabilities();
    let id = session.documents.create(DocumentKind::Pdf, caps);
    {
        let d = session.documents.get(id).unwrap();
        d.set_source_path(&path);
        d.initialize_page_layout(PageLayout::from_count(1));
        d.set_state(DocumentState::Editing);
    }
    let mut events = EventBus::new();
    let mut service = ObjectEditingService::new();
    service.open(&mut session, id, &mut events).unwrap();

    // 用 UI 同款坐标命中第二个文本对象（WXYZ，bbox 中心）。
    let (object_id, original) = {
        let d = session.documents.get(id).unwrap();
        let info = project_object_tree(id.0, d).unwrap();
        let nodes: Vec<_> = info.pages[0].objects.iter()
            .filter(|n| n.kind == "Text")
            .collect();
        assert_eq!(nodes.len(), 2, "应有两个文本对象");
        // 按 bbox y 找靠下的（WXYZ 在 y=700，ABCD 在 y=760；PDF 坐标 y 小靠下）。
        let target = nodes.iter().min_by(|a, b| a.bbox[1].partial_cmp(&b.bbox[1]).unwrap()).unwrap();
        let bbox = target.bbox;
        let oid = target.object_id;
        let hit = service.hit_test(1, bbox[0] + bbox[2] / 2.0,
            PAGE_H - (bbox[1] + bbox[3] / 2.0), PAGE_W, 0).expect("命中文本");
        assert_eq!(hit.object_id, oid, "命中的应是第二个对象");
        let insp = service.inspector(oid).unwrap();
        let orig = insp.text.unwrap().unicode.unwrap();
        assert_eq!(orig, "WXYZ", "第二个对象原文应是 WXYZ");
        service.select(&mut session, &mut events, 1, oid, false, false, false).unwrap();
        (oid, orig)
    };

    // 编辑 WXYZ → ZYXW。
    {
        let d = session.documents.get(id).unwrap();
        service.begin_edit(&session, d, &mut events, object_id, original).unwrap();
        service.commit(&session, d, &mut events, Some("ZYXW".to_string())).unwrap();
        let saver = PdfSaver::new();
        saver.apply_changes(d).unwrap();
        saver.save(d, &path, true).unwrap();
    }

    // 磁盘字节验证：解码保存后内容流，两个 Tj 各自正确。
    let pdf = lopdf::Document::load(&path).unwrap();
    let pages = pdf.get_pages();
    let page_xref = pages[&1];
    let page_obj = pdf.get_object(page_xref).unwrap();
    let contents = page_obj.as_dict().unwrap().get(b"Contents").unwrap();
    let sid = contents.as_reference().unwrap();
    let raw = pdf.get_object(sid).unwrap().as_stream().unwrap().get_plain_content().unwrap();
    let ops = decode_operators(&raw).unwrap();
    let tjs: Vec<usize> = ops.iter().enumerate()
        .filter(|(_, o)| o.name == "Tj").map(|(i, _)| i).collect();
    assert_eq!(tjs.len(), 2, "应保留两个 Tj");

    let first = text_bytes(&ops, tjs[0]);
    let second = text_bytes(&ops, tjs[1]);
    assert_eq!(first, vec![0x00, 0x41, 0x00, 0x42, 0x00, 0x43, 0x00, 0x44],
        "第一个 Tj（页眉 ABCD）必须保持不变，不能被误改");
    assert_eq!(second, vec![0x00, 0x5A, 0x00, 0x59, 0x00, 0x58, 0x00, 0x57],
        "第二个 Tj 应写成 ZYXW 的双字节字形码");

    let _ = std::fs::remove_file(&path);
}
