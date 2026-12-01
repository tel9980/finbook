//! OFD 发票识别的模拟数据烟雾测试。
//!
//! 目的：用**自己造的** OFD 发票（不依赖任何外部样本文件）跑一遍真实解析链路，
//! 把「能用的地方」和「还不行的地方」都打出来。
//!
//! 用法：`cargo run -p findb --example ofd_smoke`
//!
//! 为什么自己造而不是找真发票：真发票含纳税人识别号、金额、银行账号，不能进仓库；
//! 而 OFD 是「ZIP + 一组固定命名的 XML」，按 GB/T 33190—2016 造一份结构正确的
//! 最小包，足以验证解析器行为。造出来的票面字段刻意做成真实电子发票的样子。

use std::io::{Cursor, Write};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

fn main() {
    println!("=== OFD 发票识别 模拟数据烟雾测试 ===\n");

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("标准增值税电子普通发票（文字对象分散）", ofd_standard()),
        ("票面文字挤在一个 TextObject 里", ofd_single_text_object()),
        ("纯图片版式（无文字层）", ofd_no_text()),
        ("金额与税额对不上", ofd_amount_mismatch()),
        ("真实数电票版式（购销方信息分块 + 大写价税合计）", ofd_shudian()),
        ("不是 ZIP（损坏文件）", b"\xe8\xbf\x99\xe4\xb8\x8d\xe6\x98\xaf\xe4\xb8\x80\xe4\xb8\xaa OFD \xe6\x96\x87\xe4\xbb\xb6".to_vec()),
    ];

    for (i, (name, bytes)) in cases.iter().enumerate() {
        println!("---- 用例 {}：{} ----", i + 1, name);
        match findb::invoice_import::parse("test.ofd", bytes, "本公司") {
            Ok(p) => {
                let inv = &p.invoice;
                println!(
                    "  通道={} 引擎={} 置信度={} 需复核={}",
                    p.channel, p.engine, p.confidence, p.needs_review
                );
                println!("  发票号={:?} 代码={:?}", inv.number, inv.code);
                println!("  日期={:?} 类型={:?}", inv.date, inv.kind);
                println!("  销售方={:?}", inv.seller);
                println!("  购买方={:?}", inv.buyer);
                println!(
                    "  不含税={} 税额={} 价税合计={}",
                    inv.amount.fmt_plain(),
                    inv.tax.fmt_plain(),
                    inv.amount_tax.fmt_plain()
                );
                println!("  品名={:?}", inv.parse.item_summary);
                println!(
                    "  税号 购方={:?} 销方={:?}",
                    inv.parse.buyer_tax_no, inv.parse.seller_tax_no
                );
                if !p.warnings.is_empty() {
                    println!("  提示：");
                    for w in &p.warnings {
                        println!("    - {w}");
                    }
                }
            }
            Err(e) => println!("  解析失败：{e}"),
        }
        println!();
    }

    // 单独验证：文本层到底抽出了什么。字段识别不上时要能一眼看出是
    // 「文字没抽出来」还是「抽出来了但正则没配上」——这两种情况的修法完全不同。
    println!("---- 文本层抽取（第 1 个用例的原始文字）----");
    match findb::invoice_import::ofd_text_layer(&ofd_standard()) {
        Ok(t) => {
            for (i, line) in t.lines().enumerate() {
                println!("  {:>3}| {}", i + 1, line);
            }
        }
        Err(e) => println!("  抽取失败：{e}"),
    }
}

/// 造一个最小但完整的 OFD 包。
fn build_ofd(files: &[(&str, &str)]) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut zip = ZipWriter::new(Cursor::new(&mut buf));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, content) in files {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }
    buf
}

const OFD_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.0" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo>
      <ofd:DocID>test-doc-id-0001</ofd:DocID>
      <ofd:Title>电子发票（普通发票）</ofd:Title>
    </ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#;

const DOCUMENT_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData>
    <ofd:MaxUnitID>500</ofd:MaxUnitID>
    <ofd:PageArea>
      <ofd:PhysicalBox>0 0 210 140</ofd:PhysicalBox>
    </ofd:PageArea>
  </ofd:CommonData>
  <ofd:Pages>
    <ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/>
  </ofd:Pages>
</ofd:Document>"#;

/// 一个 TextObject（`$text` 放在 TextCode 里）。
fn text_obj(id: u32, x: f64, y: f64, s: &str) -> String {
    format!(
        r#"      <ofd:TextObject ID="{id}" Boundary="{x} {y} 80 6"><ofd:TextCode X="0" Y="0">{s}</ofd:TextCode></ofd:TextObject>"#
    )
}

/// 用例 1：真实电子发票那种「一个字段一个文字对象」的排布。
fn ofd_standard() -> Vec<u8> {
    let objs = vec![
        text_obj(101, 10.0, 10.0, "电子发票（普通发票）"),
        text_obj(102, 10.0, 20.0, "发票号码：24312000000123456789"),
        text_obj(103, 10.0, 26.0, "开票日期：2026年11月20日"),
        text_obj(104, 10.0, 32.0, "购买方名称：杭州示例科技有限公司"),
        text_obj(105, 10.0, 38.0, "销售方名称：宁波样例制造有限公司"),
        text_obj(106, 10.0, 50.0, "货物或应税劳务、服务名称：加工费"),
        text_obj(107, 10.0, 62.0, "金额：10000.00"),
        text_obj(108, 10.0, 68.0, "税额：1300.00"),
        text_obj(109, 10.0, 74.0, "价税合计（小写）：11300.00"),
    ];
    let page = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content>
    <ofd:Layer ID="100" Type="Body">
{}
    </ofd:Layer>
  </ofd:Content>
</ofd:Page>"#,
        objs.join("\n")
    );
    build_ofd(&[
        ("OFD.xml", OFD_XML),
        ("Doc_0/Document.xml", DOCUMENT_XML),
        ("Doc_0/Pages/Page_0/Content.xml", &page),
    ])
}

/// 用例 2：所有文字塞进一个 TextObject、多个 TextCode —— 很多开票软件就是这样。
fn ofd_single_text_object() -> Vec<u8> {
    let page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content>
    <ofd:Layer ID="100" Type="Body">
      <ofd:TextObject ID="101" Boundary="10 10 190 120">
        <ofd:TextCode X="0" Y="0">发票号码：24312000000987654321</ofd:TextCode>
        <ofd:TextCode X="0" Y="10">开票日期：2026年11月21日</ofd:TextCode>
        <ofd:TextCode X="0" Y="20">销售方名称：宁波样例制造有限公司</ofd:TextCode>
        <ofd:TextCode X="0" Y="30">价税合计（小写）：5650.00</ofd:TextCode>
        <ofd:TextCode X="0" Y="40">税额：650.00</ofd:TextCode>
      </ofd:TextObject>
    </ofd:Layer>
  </ofd:Content>
</ofd:Page>"#;
    build_ofd(&[
        ("OFD.xml", OFD_XML),
        ("Doc_0/Document.xml", DOCUMENT_XML),
        ("Doc_0/Pages/Page_0/Content.xml", page),
    ])
}

/// 用例 3：只有图片和线条，没有文字对象（扫描件转 OFD 的典型形态）。
fn ofd_no_text() -> Vec<u8> {
    let page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content>
    <ofd:Layer ID="100" Type="Body">
      <ofd:PathObject ID="102" Boundary="10 10 190 120" LineWidth="1">
        <ofd:AbbreviatedData>M 0 0 L 190 0 L 190 120 L 0 120 C</ofd:AbbreviatedData>
      </ofd:PathObject>
    </ofd:Layer>
  </ofd:Content>
</ofd:Page>"#;
    build_ofd(&[
        ("OFD.xml", OFD_XML),
        ("Doc_0/Document.xml", DOCUMENT_XML),
        ("Doc_0/Pages/Page_0/Content.xml", page),
    ])
}

/// 用例 4b：**真实数电票（全电发票）的典型版式**。
///
/// 这一版跟前面几例的区别，正是现实里最容易踩的：
/// - 购销方不是「销售方名称：XXX」，而是「销售方信息」一个块 + 下面单独一行「名称：XXX」
/// - 价税合计是大写在前、小写在后：`价税合计（大写）壹万壹仟叁佰元整（小写）¥11300.00`
/// - 金额栏叫「合 计」，不叫「金额」
fn ofd_shudian() -> Vec<u8> {
    let objs = vec![
        text_obj(101, 10.0, 8.0, "电子发票（普通发票）"),
        text_obj(102, 10.0, 16.0, "发票号码：24312000000123456789"),
        text_obj(103, 120.0, 16.0, "开票日期：2026年11月20日"),
        text_obj(104, 10.0, 26.0, "购买方信息"),
        text_obj(105, 14.0, 32.0, "名称：杭州示例科技有限公司"),
        text_obj(
            106,
            14.0,
            38.0,
            "统一社会信用代码/纳税人识别号：91330100MA2XXXXX1A",
        ),
        text_obj(107, 10.0, 48.0, "销售方信息"),
        text_obj(108, 14.0, 54.0, "名称：宁波样例制造有限公司"),
        text_obj(
            109,
            14.0,
            60.0,
            "统一社会信用代码/纳税人识别号：91330200MA2YYYYY2B",
        ),
        text_obj(110, 10.0, 72.0, "项目名称：加工费"),
        text_obj(111, 10.0, 84.0, "合 计 ¥10000.00 ¥1300.00"),
        text_obj(
            112,
            10.0,
            92.0,
            "价税合计（大写）壹万壹仟叁佰元整（小写）¥11300.00",
        ),
    ];
    let page = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content>
    <ofd:Layer ID="100" Type="Body">
{}
    </ofd:Layer>
  </ofd:Content>
</ofd:Page>"#,
        objs.join("\n")
    );
    build_ofd(&[
        ("OFD.xml", OFD_XML),
        ("Doc_0/Document.xml", DOCUMENT_XML),
        ("Doc_0/Pages/Page_0/Content.xml", &page),
    ])
}

/// 用例 4：金额三个数自相矛盾（现实中手改票、拼装票会出现）。
fn ofd_amount_mismatch() -> Vec<u8> {
    let objs = [
        text_obj(101, 10.0, 20.0, "发票号码：24312000000111222333"),
        text_obj(102, 10.0, 26.0, "开票日期：2026年11月22日"),
        text_obj(103, 10.0, 32.0, "销售方名称：宁波样例制造有限公司"),
        text_obj(104, 10.0, 62.0, "金额：10000.00"),
        text_obj(105, 10.0, 68.0, "税额：1300.00"),
        text_obj(106, 10.0, 74.0, "价税合计（小写）：12000.00"),
    ];
    let page = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content>
    <ofd:Layer ID="100" Type="Body">
{}
    </ofd:Layer>
  </ofd:Content>
</ofd:Page>"#,
        objs.join("\n")
    );
    build_ofd(&[
        ("OFD.xml", OFD_XML),
        ("Doc_0/Document.xml", DOCUMENT_XML),
        ("Doc_0/Pages/Page_0/Content.xml", &page),
    ])
}
