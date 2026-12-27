//! Design variants, embedded files and pad fabrication properties against a
//! mock KiCad that keeps a small board in memory — no KiCad required.
//!
//! The mock answers the way KiCad 10.0.9 was observed to: `AddEmbeddedFiles`
//! silently keeps a file whose name is taken, `SetEmbeddedFiles` replaces the
//! whole list, and `UpdateItems` stores the footprint it is sent.

use konnect_ipc::builders;
use konnect_ipc::client::design_data::{EmbeddedFileKind, FootprintVariantEdit};
use konnect_ipc::gen::kiapi;
use konnect_ipc::KiCadIpcClient;
use nng::options::Options;
use prost::Message;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What the mock board holds, and every command it was sent.
#[derive(Default)]
struct MockBoard {
    variant_commands_supported: bool,
    variants: Vec<kiapi::common::types::DesignVariant>,
    current_variant: Option<String>,
    footprints: Vec<kiapi::board::types::FootprintInstance>,
    embedded: Vec<kiapi::common::types::EmbeddedFile>,
    commands: Vec<String>,
}

struct MockKicad {
    url: String,
    board: Arc<Mutex<MockBoard>>,
    _thread: std::thread::JoinHandle<()>,
}

fn status(code: kiapi::common::ApiStatusCode) -> kiapi::common::ApiResponse {
    kiapi::common::ApiResponse {
        status: Some(kiapi::common::ApiResponseStatus {
            status: code as i32,
            error_message: String::new(),
        }),
        header: None,
        message: None,
    }
}

fn reply<M: Message>(message: &M, type_name: &str) -> kiapi::common::ApiResponse {
    kiapi::common::ApiResponse {
        message: Some(builders::pack_any(message, type_name)),
        ..status(kiapi::common::ApiStatusCode::AsOk)
    }
}

fn board_document() -> kiapi::common::types::DocumentSpecifier {
    kiapi::common::types::DocumentSpecifier {
        r#type: kiapi::common::types::DocumentType::DoctypePcb as i32,
        project: Some(kiapi::common::types::ProjectSpecifier {
            name: "mock".to_string(),
            path: "/mock".to_string(),
        }),
        identifier: Some(
            kiapi::common::types::document_specifier::Identifier::BoardFilename(
                "mock.kicad_pcb".to_string(),
            ),
        ),
    }
}

fn answer(board: &mut MockBoard, request: prost_types::Any) -> kiapi::common::ApiResponse {
    use kiapi::board::commands as board_commands;
    use kiapi::common::commands;
    let command = request
        .type_url
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_string();
    board.commands.push(command.clone());
    let ok = || status(kiapi::common::ApiStatusCode::AsOk);
    let body = request.value.as_slice();
    match command.as_str() {
        "GetOpenDocuments" => reply(
            &commands::GetOpenDocumentsResponse {
                documents: vec![board_document()],
            },
            "kiapi.common.commands.GetOpenDocumentsResponse",
        ),
        "GetVariants" | "GetCurrentVariant" | "GetEmbeddedFiles"
            if !board.variant_commands_supported =>
        {
            status(kiapi::common::ApiStatusCode::AsUnhandled)
        }
        "GetVariants" => reply(
            &commands::VariantsResponse {
                document: Some(board_document()),
                variants: board.variants.clone(),
            },
            "kiapi.common.commands.VariantsResponse",
        ),
        "GetCurrentVariant" => reply(
            &commands::CurrentVariantResponse {
                name: board.current_variant.clone(),
            },
            "kiapi.common.commands.CurrentVariantResponse",
        ),
        "GetItems" => reply(
            &commands::GetItemsResponse {
                header: None,
                items: board
                    .footprints
                    .iter()
                    .map(|footprint| {
                        builders::pack_any(footprint, "kiapi.board.types.FootprintInstance")
                    })
                    .collect(),
                status: kiapi::common::types::ItemRequestStatus::IrsOk as i32,
            },
            "kiapi.common.commands.GetItemsResponse",
        ),
        "UpdateItems" => {
            let update = commands::UpdateItems::decode(body).unwrap();
            let mut results = Vec::new();
            for item in update.items {
                let footprint =
                    kiapi::board::types::FootprintInstance::decode(item.value.as_slice()).unwrap();
                let slot = board
                    .footprints
                    .iter_mut()
                    .find(|existing| existing.id == footprint.id)
                    .expect("the mock only updates footprints it holds");
                *slot = footprint;
                results.push(commands::ItemUpdateResult {
                    status: Some(commands::ItemStatus {
                        code: commands::ItemStatusCode::IscOk as i32,
                        error_message: String::new(),
                    }),
                    item: Some(item),
                });
            }
            reply(
                &commands::UpdateItemsResponse {
                    header: None,
                    status: kiapi::common::types::ItemRequestStatus::IrsOk as i32,
                    updated_items: results,
                },
                "kiapi.common.commands.UpdateItemsResponse",
            )
        }
        "GetEmbeddedFiles" => reply(
            &kiapi::common::types::EmbeddedFiles {
                files: board.embedded.clone(),
            },
            "kiapi.common.types.EmbeddedFiles",
        ),
        "AddEmbeddedFiles" => {
            let add = board_commands::AddEmbeddedFiles::decode(body).unwrap();
            for file in add.files.unwrap_or_default().files {
                // KiCad keeps the file it already has, without an error.
                if !board
                    .embedded
                    .iter()
                    .any(|existing| existing.name == file.name)
                {
                    board.embedded.push(file);
                }
            }
            ok()
        }
        "SetEmbeddedFiles" => {
            let set = board_commands::SetEmbeddedFiles::decode(body).unwrap();
            board.embedded = set.files.unwrap_or_default().files;
            ok()
        }
        other => panic!("the mock has no answer for {other}"),
    }
}

fn spawn_mock(board: MockBoard) -> MockKicad {
    static NEXT_MOCK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let url = format!(
        "inproc://mock-design-data-{}",
        NEXT_MOCK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    // Listen before returning: the client dials as soon as it has the URL.
    let socket = nng::Socket::new(nng::Protocol::Rep0).expect("mock rep socket");
    socket
        .set_opt::<nng::options::RecvTimeout>(Some(Duration::from_secs(20)))
        .unwrap();
    socket.listen(&url).expect("mock listen");
    let board = Arc::new(Mutex::new(board));
    let served = board.clone();
    let thread = std::thread::spawn(move || {
        while let Ok(message) = socket.recv() {
            let Ok(request) = kiapi::common::ApiRequest::decode(message.as_slice()) else {
                break;
            };
            let response = answer(
                &mut served.lock().unwrap(),
                request.message.expect("request must pack a command"),
            );
            if socket
                .send(nng::Message::from(response.encode_to_vec().as_slice()))
                .is_err()
            {
                break;
            }
        }
    });
    MockKicad {
        url,
        board,
        _thread: thread,
    }
}

fn text_field(text: &str) -> Option<kiapi::board::types::Field> {
    Some(kiapi::board::types::Field {
        text: Some(kiapi::board::types::BoardText {
            text: Some(kiapi::common::types::Text {
                text: text.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn pad(id: &str, number: &str) -> prost_types::Any {
    builders::pack_any(
        &kiapi::board::types::Pad {
            id: Some(kiapi::common::types::Kiid {
                value: id.to_string(),
            }),
            number: number.to_string(),
            fab_property: kiapi::board::types::PadFabricationProperty::PfpNone as i32,
            ..Default::default()
        },
        "kiapi.board.types.Pad",
    )
}

/// A two-terminal part that is excluded from the BOM, with one pad number
/// used twice and one symbol unit.
fn resistor() -> kiapi::board::types::FootprintInstance {
    kiapi::board::types::FootprintInstance {
        id: Some(kiapi::common::types::Kiid {
            value: "fp-r1".to_string(),
        }),
        reference_field: text_field("R1"),
        attributes: Some(kiapi::board::types::FootprintAttributes {
            exclude_from_bill_of_materials: true,
            ..Default::default()
        }),
        definition: Some(kiapi::board::types::Footprint {
            items: vec![pad("pad-a", "1"), pad("pad-b", "2"), pad("pad-c", "2")],
            ..Default::default()
        }),
        symbol_units: vec![kiapi::board::types::FootprintUnitInfo {
            name: "A".to_string(),
            pin_numbers: vec!["1".to_string(), "2".to_string()],
        }],
        ..Default::default()
    }
}

fn file(name: &str) -> kiapi::common::types::EmbeddedFile {
    kiapi::common::types::EmbeddedFile {
        name: name.to_string(),
        r#type: kiapi::common::types::EmbeddedFileType::EftOther as i32,
        data: b"old".to_vec(),
        data_hash: "HASH".to_string(),
    }
}

fn count(board: &MockBoard, command: &str) -> usize {
    board
        .commands
        .iter()
        .filter(|sent| *sent == command)
        .count()
}

#[test]
fn a_kicad_without_the_commands_is_reported_as_such_not_as_a_failure() {
    let mock = spawn_mock(MockBoard::default());
    let client = KiCadIpcClient::new(&mock.url);
    let document = client.get_open_documents().unwrap().remove(0);
    assert_eq!(
        client.get_variant_registry_in(document.clone()).unwrap(),
        None
    );
    assert_eq!(client.get_embedded_files_in(document).unwrap(), None);
}

#[test]
fn the_registry_carries_the_variants_and_the_active_one() {
    let mock = spawn_mock(MockBoard {
        variant_commands_supported: true,
        variants: vec![kiapi::common::types::DesignVariant {
            name: "Lite".to_string(),
            description: "fewer parts".to_string(),
        }],
        current_variant: Some("Lite".to_string()),
        ..Default::default()
    });
    let client = KiCadIpcClient::new(&mock.url);
    let registry = client
        .get_variant_registry_in(board_document())
        .unwrap()
        .expect("the mock has variant commands");
    assert_eq!(registry.variants[0].name, "Lite");
    assert_eq!(registry.variants[0].description, "fewer parts");
    assert_eq!(registry.current.as_deref(), Some("Lite"));
}

#[test]
fn a_new_variant_record_starts_from_the_base_flags_and_keeps_the_rest_of_the_footprint() {
    let mock = spawn_mock(MockBoard {
        footprints: vec![resistor()],
        ..Default::default()
    });
    let client = KiCadIpcClient::new(&mock.url);
    let edit = FootprintVariantEdit {
        variant: "Lite".to_string(),
        do_not_populate: Some(true),
        set_fields: vec![("Value".to_string(), "DNF".to_string())],
        ..Default::default()
    };
    let observed = client
        .set_footprint_variant_in(board_document(), "R1", &edit)
        .unwrap();
    assert_eq!(observed.variants.len(), 1);
    let record = &observed.variants[0];
    assert!(record.do_not_populate);
    // Not asked for, so the record takes the footprint's own setting.
    assert!(record.exclude_from_bom);
    assert_eq!(record.fields["Value"], "DNF");

    let board = mock.board.lock().unwrap();
    let stored = &board.footprints[0];
    assert_eq!(stored.definition.as_ref().unwrap().items.len(), 3);
    assert_eq!(stored.symbol_units.len(), 1);
    assert_eq!(count(&board, "UpdateItems"), 1);
}

#[test]
fn reset_alone_drops_the_record_and_a_later_edit_changes_only_what_it_names() {
    let mut footprint = resistor();
    footprint.variants = vec![
        kiapi::board::types::FootprintVariant {
            name: "Lite".to_string(),
            do_not_populate: true,
            fields: [
                ("Value".to_string(), "DNF".to_string()),
                ("MPN".to_string(), "X".to_string()),
            ]
            .into(),
            ..Default::default()
        },
        kiapi::board::types::FootprintVariant {
            name: "Pro".to_string(),
            ..Default::default()
        },
    ];
    let mock = spawn_mock(MockBoard {
        footprints: vec![footprint],
        ..Default::default()
    });
    let client = KiCadIpcClient::new(&mock.url);

    let clear_one = FootprintVariantEdit {
        variant: "Lite".to_string(),
        clear_fields: vec!["MPN".to_string()],
        ..Default::default()
    };
    let observed = client
        .set_footprint_variant_in(board_document(), "R1", &clear_one)
        .unwrap();
    let lite = observed
        .variants
        .iter()
        .find(|record| record.variant == "Lite")
        .unwrap();
    assert!(lite.do_not_populate);
    assert_eq!(lite.fields.len(), 1);
    assert_eq!(lite.fields["Value"], "DNF");

    let reset = FootprintVariantEdit {
        variant: "Lite".to_string(),
        reset: true,
        ..Default::default()
    };
    let observed = client
        .set_footprint_variant_in(board_document(), "R1", &reset)
        .unwrap();
    assert_eq!(
        observed
            .variants
            .iter()
            .map(|record| record.variant.as_str())
            .collect::<Vec<_>>(),
        ["Pro"]
    );
}

#[test]
fn a_missing_footprint_sends_no_update() {
    let mock = spawn_mock(MockBoard {
        footprints: vec![resistor()],
        ..Default::default()
    });
    let client = KiCadIpcClient::new(&mock.url);
    let edit = FootprintVariantEdit {
        variant: "Lite".to_string(),
        do_not_populate: Some(true),
        ..Default::default()
    };
    assert!(client
        .set_footprint_variant_in(board_document(), "R9", &edit)
        .is_err());
    assert_eq!(count(&mock.board.lock().unwrap(), "UpdateItems"), 0);
}

#[test]
fn adding_a_file_sends_it_alone_and_leaves_the_hash_to_kicad() {
    let mock = spawn_mock(MockBoard {
        variant_commands_supported: true,
        embedded: vec![file("keep.bin")],
        ..Default::default()
    });
    let client = KiCadIpcClient::new(&mock.url);
    client
        .add_embedded_file_in(
            board_document(),
            "sheet.pdf",
            EmbeddedFileKind::Datasheet,
            b"payload".to_vec(),
            false,
        )
        .unwrap();
    let board = mock.board.lock().unwrap();
    assert_eq!(board.commands, ["AddEmbeddedFiles"]);
    assert_eq!(board.embedded.len(), 2);
    let added = &board.embedded[1];
    assert_eq!(added.name, "sheet.pdf");
    assert_eq!(
        added.r#type,
        kiapi::common::types::EmbeddedFileType::EftDatasheet as i32
    );
    assert_eq!(added.data, b"payload");
    assert_eq!(added.data_hash, "");
}

#[test]
fn replacing_a_file_rewrites_the_list_with_every_other_file_as_it_was() {
    let mock = spawn_mock(MockBoard {
        variant_commands_supported: true,
        embedded: vec![file("keep.bin"), file("sheet.pdf")],
        ..Default::default()
    });
    let client = KiCadIpcClient::new(&mock.url);
    client
        .add_embedded_file_in(
            board_document(),
            "sheet.pdf",
            EmbeddedFileKind::Datasheet,
            b"new".to_vec(),
            true,
        )
        .unwrap();
    let board = mock.board.lock().unwrap();
    assert_eq!(board.commands, ["GetEmbeddedFiles", "SetEmbeddedFiles"]);
    assert_eq!(board.embedded.len(), 2);
    assert_eq!(board.embedded[0], file("keep.bin"));
    assert_eq!(board.embedded[1].name, "sheet.pdf");
    assert_eq!(board.embedded[1].data, b"new");
}

#[test]
fn removing_a_file_that_is_not_there_sends_nothing() {
    let mock = spawn_mock(MockBoard {
        variant_commands_supported: true,
        embedded: vec![file("keep.bin"), file("gone.bin")],
        ..Default::default()
    });
    let client = KiCadIpcClient::new(&mock.url);
    assert!(!client
        .remove_embedded_file_in(board_document(), "absent.bin")
        .unwrap());
    assert_eq!(count(&mock.board.lock().unwrap(), "SetEmbeddedFiles"), 0);
    assert!(client
        .remove_embedded_file_in(board_document(), "gone.bin")
        .unwrap());
    let board = mock.board.lock().unwrap();
    assert_eq!(board.embedded, vec![file("keep.bin")]);
}

#[test]
fn a_fabrication_property_reaches_every_pad_with_the_number_and_no_other() {
    let mock = spawn_mock(MockBoard {
        footprints: vec![resistor()],
        ..Default::default()
    });
    let client = KiCadIpcClient::new(&mock.url);
    let pads = client
        .set_pad_fab_properties_in(
            board_document(),
            "R1",
            &[("2".to_string(), "testpoint".to_string())],
        )
        .unwrap();
    assert_eq!(
        pads.iter()
            .map(|pad| (pad.number.as_str(), pad.fab_property.as_str()))
            .collect::<Vec<_>>(),
        [("1", "none"), ("2", "testpoint"), ("2", "testpoint")]
    );
    let extras = client
        .get_footprint_pad_extras_in(board_document(), "R1")
        .unwrap()
        .unwrap();
    assert_eq!(extras.symbol_units[0].pin_numbers, ["1", "2"]);
}

#[test]
fn an_unknown_pad_number_or_property_changes_nothing() {
    let mock = spawn_mock(MockBoard {
        footprints: vec![resistor()],
        ..Default::default()
    });
    let client = KiCadIpcClient::new(&mock.url);
    for change in [("7", "testpoint"), ("1", "gold")] {
        assert!(client
            .set_pad_fab_properties_in(
                board_document(),
                "R1",
                &[(change.0.to_string(), change.1.to_string())],
            )
            .is_err());
    }
    assert_eq!(count(&mock.board.lock().unwrap(), "UpdateItems"), 0);
}
