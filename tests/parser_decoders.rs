//! Regression tests for the local patches to the vendored parser that let it
//! read demos from CS2 builds 14197+ (Nov 2026). Before them every such demo
//! failed with `EntityNotFound`: the entity bitstream went out of step on the
//! first field it misread, and the next entity index read was garbage.
//!
//! See `vendor/REGENERATING.md` ("Local patches") for the upstream commits.

use demoparser::first_pass::read_bits::Bitreader;
use demoparser::first_pass::sendtables::{
    fixed8_decoder, ConstructorField, FieldCategory, FieldType,
};
use demoparser::second_pass::decoder::{Decoder, QfMapper};
use demoparser::second_pass::variants::Variant;

fn no_qf() -> QfMapper {
    QfMapper { map: vec![] }
}

/// The "fixed8" encoder sends 8-bit fields as one raw byte. Read as a varint,
/// 0x85 would also swallow the following byte.
#[test]
fn fixed8_fields_read_exactly_one_byte() {
    let qf = no_qf();
    let bytes = [0x85, 0x01, 0xff, 0x7f];
    let mut br = Bitreader::new(&bytes);
    assert_eq!(
        br.decode(&Decoder::Fixed8Decoder, &qf),
        Ok(Variant::U32(0x85))
    );
    assert_eq!(
        br.decode(&Decoder::Fixed8Unsigned64Decoder, &qf),
        Ok(Variant::U64(1))
    );
    assert_eq!(
        br.decode(&Decoder::Fixed8SignedDecoder, &qf),
        Ok(Variant::I32(-1))
    );
    assert_eq!(
        br.decode(&Decoder::Fixed8SignedDecoder, &qf),
        Ok(Variant::I32(127))
    );
}

/// Each fixed8 decoder keeps the Variant type the field had as a varint, so
/// downstream prop lookups (team numbers, enums) see the same types as before.
#[test]
fn fixed8_keeps_the_original_variant_type() {
    assert_eq!(
        fixed8_decoder(&Decoder::UnsignedDecoder),
        Decoder::Fixed8Decoder
    );
    assert_eq!(
        fixed8_decoder(&Decoder::SignedDecoder),
        Decoder::Fixed8SignedDecoder
    );
    assert_eq!(
        fixed8_decoder(&Decoder::Unsigned64Decoder),
        Decoder::Fixed8Unsigned64Decoder
    );
}

fn field(var_type: &str, encoder: &str) -> ConstructorField {
    ConstructorField {
        var_name: "m_primaryGraphId".to_string(),
        var_type: var_type.to_string(),
        send_node: String::new(),
        serializer_name: None,
        encoder: encoder.to_string(),
        encode_flags: 0,
        bitcount: 0,
        low_value: 0.0,
        high_value: 0.0,
        field_type: FieldType {
            base_type: var_type.to_string(),
            generic_type: None,
            pointer: false,
            count: None,
            element_type: None,
        },
        decoder: Decoder::BaseDecoder,
        category: FieldCategory::Value,
        field_enum_type: None,
        serializer: None,
        base_decoder: None,
        child_decoder: None,
    }
}

/// ResourceId_t is a 64-bit hash. Read as a 32-bit varint, a hash above 35
/// bits leaves bytes behind that are read as the next fields.
#[test]
fn resource_id_is_decoded_as_64_bit() {
    let mut qf = no_qf();
    assert_eq!(
        field("ResourceId_t", "").find_decoder(&mut qf),
        Decoder::Unsigned64Decoder
    );
    assert_eq!(
        field("ResourceId_t", "fixed64").find_decoder(&mut qf),
        Decoder::Fixed64Decoder
    );
}
