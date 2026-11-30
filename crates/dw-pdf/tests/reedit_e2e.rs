//! 连续两次编辑同一对象（用户实测场景）：第一次改 1→2 提交，第二次双击再编辑并提交。
//! 验证 Core 层从 open → hit → select → beginEdit → commit → beginEdit → commit → save → reload
//! 全链无状态残留；若后端正常，则「卡住」根因必在 UI 事件层。

use std::path::PathBuf;

use dw_core::document::{DocumentId, DocumentKind, DocumentState, PageLayout};
use dw_core::driver::ISave;
use dw_core::eventbus::EventBus;
use dw_core::page::PageId;
use dw_core::session::Session;
use dw_core::object::ObjectKind;
use dw_pdf::editing_service::ObjectEditingService;
use dw_pdf::object_tree_view::project_object_tree;
use dw_pdf::parser::PdfParser;
use dw_pdf::save::PdfSaver;
use lopdf::{dictionary, Document as Pdf, Object, Stream};

const PAGE_W: f64 = 595.0;
const PAGE_H: f64 = 842.0;

fn write_pdf(path: &PathBuf) {
    let mut pdf = Pdf::with_version("1.5");
    let pages_id = pdf.new_object_id();
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
/CMapName /DwReedit def\n/CMapType 2 def\n\
1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
4 beginbfchar\n<0041> <0041>\n<0042> <0042>\n<0043> <0043>\n<0044> <0044>\nendbfchar\n\
endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n%",
    );
    cmap.push_str(&"padding-for-compression ".repeat(24));
    cmap.push('\n');
    let mut cmap_stream = Stream::new(dictionary! {}, cmap.into_bytes());
    cmap_stream.compress().expect("ToUnicode 可压缩");
    let cmap_id = pdf.add_object(cmap_stream);
    let font_id = pdf.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "DwReedit",
        "Encoding" => "Identity-H", "ToUnicode" => cmap_id,
    });
    let resources_id = pdf.add_object(dictionary! { "Font" => dictionary! { "F1" => font_id } });
    let content_id = pdf.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 12 Tf 72 720 Td <0041004200430044> Tj ET".to_vec(),
    ));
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
    pdf.save(path).expect("样例 PDF 保存成功");
}

fn disk_text(path: &PathBuf) -> String {
    let document = dw_core::document::Document::new(
        DocumentId(99), DocumentKind::Pdf, DocumentKind::Pdf.declared_capabilities(),
    );
    document.set_source_path(path);
    let result = PdfParser::new().parse(&document).expect("落盘 PDF 可解析");
    let page = result.tree.get_page(PageId::new(1)).expect("第一页存在");
    let texts: Vec<String> = page.objects.values()
        .filter(|o| o.kind == ObjectKind::Text)
        .filter_map(|o| o.as_text().and_then(|t| t.unicode.clone()))
        .collect();
    assert_eq!(texts.len(), 1, "落盘后恰好一个文本对象");
    texts.into_iter().next().unwrap()
}

#[test]
fn reedit_same_object_twice_then_save() {
    let path = std::env::temp_dir().join("dw-reedit-e2e.pdf");
    write_pdf(&path);

    let mut session = Session::create();
    let caps = DocumentKind::Pdf.declared_capabilities();
    let id = session.documents.create(DocumentKind::Pdf, caps);
    {
        let document = session.documents.get(id).expect("文档存在");
        document.set_source_path(&path);
        document.mutate(|inner| inner.metadata.file_size = std::fs::metadata(&path).unwrap().len());
        document.initialize_page_layout(PageLayout::from_count(1));
        document.set_state(DocumentState::Editing);
    }
    let mut events = EventBus::new();
    let mut service = ObjectEditingService::new();
    service.open(&mut session, id, &mut events).expect("打开编辑服务");

    // UI 同款：命中 → 选择。
    let object_id = {
        let document = session.documents.get(id).unwrap();
        let info = project_object_tree(id.0, document).expect("对象树投影");
        let node = info.pages[0].objects.iter().find(|n| n.kind == "Text").unwrap();
        let bbox = node.bbox;
        let oid = node.object_id;
        let hit = service.hit_test(1, bbox[0] + bbox[2] / 2.0, PAGE_H - (bbox[1] + bbox[3] / 2.0), PAGE_W, 0)
            .expect("命中文本");
        assert_eq!(hit.object_id, oid);
        service.select(&mut session, &mut events, 1, oid, false, false, false).expect("选择成功");
        oid
    };

    // 第一次编辑：ABCD → DCBA。
    {
        let document = session.documents.get(id).unwrap();
        service.begin_edit(&session, document, &mut events, object_id, "ABCD".into()).expect("第一次进入编辑");
        let c1 = service.commit(&session, document, &mut events, Some("DCBA".into())).expect("第一次提交");
        assert_eq!(c1.after_version, c1.before_version + 1);
    }
    assert!(service.snapshot(&session, session.documents.get(id).unwrap(), 1, 1.0).editing.active == false,
        "第一次提交后不得残留编辑态");

    // 第二次编辑（用户再次双击）：从对象树当前值再开事务，DCBA → BADC。
    {
        let document = session.documents.get(id).unwrap();
        let current = service.inspector(object_id).unwrap().text.unwrap().unicode.unwrap();
        assert_eq!(current, "DCBA", "第一次提交后对象树应是新值");
        service.begin_edit(&session, document, &mut events, object_id, current).expect("第二次进入编辑");
        assert!(service.snapshot(&session, document, 1, 1.0).editing.active);
        let c2 = service.commit(&session, document, &mut events, Some("BADC".into())).expect("第二次提交");
        assert_eq!(c2.after_version, c2.before_version + 1, "第二次提交版本仍应递增");
    }

    // 保存后磁盘是第二次的文本。
    {
        let document = session.documents.get(id).unwrap();
        let saver = PdfSaver::new();
        saver.apply_changes(document).expect("应用变更");
        saver.save(document, &path, true).expect("保存成功");
    }
    assert_eq!(disk_text(&path), "BADC", "磁盘文本应是第二次提交值");

    // 提交后 cancel 应明确报错（不能静默卡住）。
    assert!(service.cancel(&mut events).is_err(), "无事务时 cancel 应报错而非静默");

    let _ = std::fs::remove_file(&path);
}
