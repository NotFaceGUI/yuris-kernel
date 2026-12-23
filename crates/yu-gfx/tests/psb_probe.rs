//! `CG[FILE]` 的 `.psb` 探测:图层标记与资产尺寸回填在命令时刻完成。

use std::cell::RefCell;
use std::rc::Rc;

use yu_format::yscm::{Arg as FmtArg, Command as FmtCommand, CommandTable};
use yu_gfx::{GfxConfig, GfxState, LayerId, ParamTable, PsbProbe, SizeU32, TextureRef, Viewport};
use yu_rt::event::{ArgValue, Domain, VmEvent};
use yu_rt::tables::YscmTable;
use yu_rt::value::Value;

#[derive(Default)]
struct FakeProbe {
    calls: Rc<RefCell<Vec<(Vec<u8>, Vec<u8>)>>>,
}

impl PsbProbe for FakeProbe {
    fn probe_layer(
        &mut self,
        layer: &LayerId,
        _seq: u64,
        asset: &[u8],
        _size: Option<SizeU32>,
    ) -> Option<SizeU32> {
        self.calls
            .borrow_mut()
            .push((layer.as_bytes().to_vec(), asset.to_vec()));
        asset.ends_with(b"model").then_some(SizeU32 {
            width: 800,
            height: 1080,
        })
    }
}

fn table() -> ParamTable {
    let fmt = CommandTable {
        version: 495,
        commands: vec![FmtCommand {
            name: "CG".into(),
            argc: 9,
            args: ["ID", "FILE", "E", "A", "X", "Y", "Z", "SX", "SY"]
                .iter()
                .map(|name| FmtArg {
                    name: (*name).into(),
                    flag: if matches!(*name, "ID" | "FILE") { 1 } else { 0 },
                    kind: 0,
                })
                .collect(),
        }],
        messages: Vec::new(),
        key_table: Box::new([0u8; 256]),
    };
    ParamTable::new(YscmTable::from_format(fmt).expect("synthetic yscm"))
}

fn cg(table: &ParamTable, id: &str, file: &[u8]) -> VmEvent {
    let slot = |name: &str| {
        table
            .params("CG")
            .expect("CG")
            .iter()
            .position(|param| param.name == name)
            .map(|index| u8::try_from(index).expect("slot"))
            .expect("param")
    };
    VmEvent::DomainCall {
        frame: 1,
        domain: Domain::Graphics,
        name: "CG".to_string(),
        args: vec![
            ArgValue::new(slot("ID"), Value::Str(id.as_bytes().to_vec())),
            ArgValue::new(slot("FILE"), Value::Str(file.to_vec())),
            ArgValue::new(slot("E"), Value::Int(1)),
            ArgValue::new(slot("A"), Value::Int(256)),
        ],
        script: None,
        pc: None,
    }
}

#[test]
fn cg_marks_psb_layers_and_backfills_asset_size() {
    let table = table();
    let mut gfx = GfxState::new(table.clone(), GfxConfig::new(Viewport::new(8, 8)));
    let calls = Rc::new(RefCell::new(Vec::new()));
    gfx.set_psb_probe(Box::new(FakeProbe {
        calls: Rc::clone(&calls),
    }));
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        cg(&table, "A", b"cg/model"),
        cg(&table, "B", b"cg/plain.png"),
        VmEvent::FrameEnd { frame: 1 },
    ]);

    let frame = gfx.frame();
    let a = frame
        .layers
        .iter()
        .find(|layer| layer.id.as_bytes() == b":/W0/A")
        .expect("A layer");
    let b = frame
        .layers
        .iter()
        .find(|layer| layer.id.as_bytes() == b":/W0/B")
        .expect("B layer");
    assert!(a.emote, "model 资产应标记 E-mote 层");
    assert!(!b.emote, "普通图片不应标记 E-mote 层");
    assert_eq!(a.texture, TextureRef::Asset(b"cg/model".to_vec()));
    assert!(gfx.is_emote_asset(b"cg/model"));
    assert!(!gfx.is_emote_asset(b"cg/plain.png"));
    let calls = calls.borrow();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].1, b"cg/model".to_vec());
}

#[test]
fn non_emote_probe_is_cached_until_asset_changes() {
    let table = table();
    let mut gfx = GfxState::new(table.clone(), GfxConfig::new(Viewport::new(8, 8)));
    let calls = Rc::new(RefCell::new(Vec::new()));
    gfx.set_psb_probe(Box::new(FakeProbe {
        calls: Rc::clone(&calls),
    }));
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        cg(&table, "B", b"cg/plain.png"),
        // 同层同资产重复 CG[FILE]/CG 更新:不得再付一次探针。
        cg(&table, "B", b"cg/plain.png"),
        cg(&table, "B", b"cg/plain.png"),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    assert_eq!(calls.borrow().len(), 1, "非 E-mote 负缓存命中");
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 2 },
        // 换资产必须重新探测。
        cg(&table, "B", b"cg/plain2.png"),
        cg(&table, "B", b"cg/plain2.png"),
        VmEvent::FrameEnd { frame: 2 },
    ]);
    assert_eq!(calls.borrow().len(), 2, "资产变更后重新探测,之后再次缓存");
    assert_eq!(calls.borrow()[1].1, b"cg/plain2.png".to_vec());
}
