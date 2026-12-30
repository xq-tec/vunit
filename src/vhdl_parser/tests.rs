// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Tests of the VHDL parser, most of them ported from `tests/unit/test_vhdl_parser.py`.

use super::*;
use crate::diagnostics::Position;

fn parse(code: &str) -> VhdlDesignFile {
    VhdlDesignFile::parse(code.as_bytes()).unwrap()
}

fn parse_single_entity(code: &str) -> VhdlEntity {
    let design_file = parse(code);
    assert_eq!(design_file.entities.len(), 1);
    design_file.entities.into_iter().next().unwrap()
}

fn parse_single_package(code: &str) -> VhdlPackage {
    let design_file = parse(code);
    assert_eq!(design_file.packages.len(), 1);
    design_file.packages.into_iter().next().unwrap()
}

fn parse_single_context(code: &str) -> VhdlContext {
    let design_file = parse(code);
    assert_eq!(design_file.contexts.len(), 1);
    design_file.contexts.into_iter().next().unwrap()
}

fn generic_names(entity: &VhdlEntity) -> Vec<&str> {
    entity
        .generics
        .iter()
        .map(|generic| generic.identifier.as_str())
        .collect()
}

#[test]
fn parsing_empty() {
    let design_file = parse("");
    assert!(design_file.entities.is_empty());
    assert!(design_file.packages.is_empty());
    assert!(design_file.architectures.is_empty());
}

#[test]
fn parsing_simple_entity() {
    let entity = parse_single_entity("entity simple is\nend entity;\n");
    assert_eq!(entity.identifier, "simple");
    assert!(entity.ports.is_empty());
    assert!(entity.generics.is_empty());
}

#[test]
fn entity_range_covers_name() {
    let entity = parse_single_entity("\n  entity Simple is\nend entity;\n");
    assert_eq!(
        entity.range,
        Range {
            start: Position {
                line: 2,
                column: 10
            },
            end: Position {
                line: 2,
                column: 15
            },
        }
    );
}

#[test]
fn parsing_entity_with_package_generic() {
    let entity = parse_single_entity(
        "\
entity ent is
  generic (
    package p is new work.pkg generic map (c => 1, b => 2);
    package_g : integer
    );
end entity;
",
    );
    assert_eq!(entity.identifier, "ent");
    assert!(entity.ports.is_empty());
    assert_eq!(generic_names(&entity), ["package_g"]);
    assert_eq!(entity.generics[0].subtype_indication.type_mark, "integer");
}

#[test]
fn parsing_entity_with_type_generic() {
    let entity = parse_single_entity(
        "\
entity ent is
  generic (
    type t;
    type_g : integer
    );
end entity;
",
    );
    assert_eq!(generic_names(&entity), ["type_g"]);
    assert_eq!(entity.generics[0].subtype_indication.type_mark, "integer");
}

#[test]
fn parsing_entity_with_string_semicolon_colon() {
    let entity = parse_single_entity(
        r#"entity ent is
  generic (
        const : string := "a;a";
        const2 : string := ";a""a;a";
        const3 : string := ": a b c :"
    );
end entity;
"#,
    );
    assert_eq!(generic_names(&entity), ["const", "const2", "const3"]);
    for generic in &entity.generics {
        assert_eq!(generic.subtype_indication.type_mark, "string");
    }
    assert_eq!(entity.generics[0].init_value.as_deref(), Some(r#""a;a""#));
    assert_eq!(
        entity.generics[1].init_value.as_deref(),
        Some(r#"";a""a;a""#)
    );
    assert_eq!(
        entity.generics[2].init_value.as_deref(),
        Some(r#"": a b c :""#)
    );
}

#[test]
fn parsing_entity_with_function_generic() {
    let entity = parse_single_entity(
        "\
entity ent is
  generic (
    function f(a : integer; b : integer) return integer;
    function_g : boolean;
    impure function if(a : integer; b : integer) return integer;
    procedure_g : boolean;
    procedure p(a : integer; b : integer)
    );
end entity;
",
    );
    assert_eq!(generic_names(&entity), ["function_g", "procedure_g"]);
    assert_eq!(entity.generics[0].subtype_indication.type_mark, "boolean");
    assert_eq!(entity.generics[1].subtype_indication.type_mark, "boolean");
}

#[test]
fn getting_entities_from_design_file() {
    let design_file = parse(
        "
entity entity1 is
end entity;

package package1 is
end package;

entity entity2 is
end entity;
",
    );
    let names: Vec<_> = design_file
        .entities
        .iter()
        .map(|entity| entity.identifier.as_str())
        .collect();
    assert_eq!(names, ["entity1", "entity2"]);
}

#[test]
fn getting_architectures_from_design_file() {
    let design_file = parse(
        "
entity foo is
end entity;

architecture rtl of foo is
begin
end architecture;
",
    );
    assert_eq!(design_file.entities.len(), 1);
    assert_eq!(design_file.architectures.len(), 1);
    assert_eq!(design_file.architectures[0].entity, "foo");
    assert_eq!(design_file.architectures[0].identifier, "rtl");
}

#[test]
fn parsing_references() {
    let design_file = parse(
        "
library name1;
 use name1.foo.all;

library ieee ;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;

use name1.bla.all;

library lib1,lib2, lib3;
use lib1.foo, lib2.bar,lib3.xyz;

context name1.is_identifier;

entity work1.foo1
entity work1.foo1(a1)
for all : bar use entity work2.foo2
for all : bar use entity work2.foo2 (a2)
for foo : bar use configuration work.cfg

entity foo is -- False
configuration bar of ent -- False

package new_pkg is new lib.pkg;
",
    );
    let mut references = design_file.references;
    references.sort();
    let mut expected = vec![
        VhdlReference::new(ReferenceType::Configuration, "work", "cfg", None),
        VhdlReference::new(ReferenceType::Context, "name1", "is_identifier", None),
        VhdlReference::new(ReferenceType::Entity, "work1", "foo1", Some("a1")),
        VhdlReference::new(ReferenceType::Entity, "work1", "foo1", None),
        VhdlReference::new(ReferenceType::Entity, "work2", "foo2", Some("a2")),
        VhdlReference::new(ReferenceType::Entity, "work2", "foo2", None),
        VhdlReference::new(ReferenceType::Package, "ieee", "numeric_std", Some("all")),
        VhdlReference::new(
            ReferenceType::Package,
            "ieee",
            "std_logic_1164",
            Some("all"),
        ),
        VhdlReference::new(ReferenceType::Package, "lib1", "foo", None),
        VhdlReference::new(ReferenceType::Package, "lib2", "bar", None),
        VhdlReference::new(ReferenceType::Package, "lib3", "xyz", None),
        VhdlReference::new(ReferenceType::Package, "name1", "bla", Some("all")),
        VhdlReference::new(ReferenceType::Package, "name1", "foo", Some("all")),
        VhdlReference::new(ReferenceType::Package, "lib", "pkg", None),
    ];
    expected.sort();
    assert_eq!(references, expected);
}

#[test]
fn library_clauses_are_found_in_order_without_duplicates() {
    let design_file = parse(
        "
library IEEE;
library lib1,Lib2 , lib3 ;
-- library commented;
library lib1;
library work;
use lib4.pkg.all;
",
    );
    assert_eq!(
        design_file.library_clauses,
        ["ieee", "lib1", "lib2", "lib3", "work"]
    );
}

/// Library clauses are also found if a name starts with a Latin-1 letter outside ASCII, or is an
/// extended identifier with doubled backslashes.
#[test]
fn library_clauses_of_latin1_and_extended_names() {
    let design_file =
        VhdlDesignFile::parse(b"library \xC4Lib, \\a\\\\b\\;\nuse \\My Lib\\.pkg.all;\n").unwrap();
    assert_eq!(design_file.library_clauses, ["\u{e4}lib", r"\a\\b\"]);
    assert_eq!(
        design_file.references,
        [VhdlReference::new(
            ReferenceType::Package,
            r"\my lib\",
            "pkg",
            Some("all")
        )]
    );
}

#[test]
fn references_are_lowercase() {
    let design_file = parse("use Lib.Pkg.All;");
    assert_eq!(
        design_file.references,
        [
            VhdlReference::new(ReferenceType::Package, "lib", "pkg", Some("all"))
                .with_spelling("Pkg".to_owned())
        ]
    );
}

fn check_generics_max_value_enable_foo(entity: &VhdlEntity) {
    assert_eq!(entity.identifier, "name");
    assert!(entity.ports.is_empty());
    assert_eq!(generic_names(entity), ["max_value", "enable_foo"]);

    let max_value = &entity.generics[0];
    assert_eq!(max_value.init_value.as_deref(), Some("(2-19)*4"));
    assert_eq!(max_value.mode, None);
    assert_eq!(
        max_value.subtype_indication.code,
        "integer range 2-2 to 2**10"
    );
    assert_eq!(max_value.subtype_indication.type_mark, "integer");

    let enable_foo = &entity.generics[1];
    assert_eq!(enable_foo.init_value, None);
    assert_eq!(enable_foo.mode, None);
    assert_eq!(enable_foo.subtype_indication.code, "boolean");
    assert_eq!(enable_foo.subtype_indication.type_mark, "boolean");
}

#[test]
fn parsing_entity_with_generics() {
    let entity = parse_single_entity(
        "\
entity name is
   generic (max_value : integer range 2-2 to 2**10 := (2-19)*4;
            enable_foo : boolean
   );
end entity;
",
    );
    check_generics_max_value_enable_foo(&entity);
}

#[test]
fn parsing_entity_with_generics_and_trailing_semicolon() {
    let entity = parse_single_entity(
        "\
entity name is
   generic (max_value : integer range 2-2 to 2**10 := (2-19)*4;
            enable_foo : boolean  ;
   );
end entity;
",
    );
    check_generics_max_value_enable_foo(&entity);
}

#[test]
fn parsing_entity_with_generics_corner_cases() {
    parse_single_entity("entity name is end entity;\n");

    for code in [
        "entity name is generic(g : t); end entity;\n",
        "entity name is generic\n(\ng : t\n);\nend entity;\n",
        "end architecture; entity name is generic\n(\ng : t\n);\nend entity;\n",
    ] {
        assert_eq!(generic_names(&parse_single_entity(code)), ["g"]);
    }

    let entity = parse_single_entity("entity name is foo_generic\n(\ng : t\n);\nend entity;\n");
    assert!(entity.generics.is_empty());
}

fn check_entity_with_ports(entity: &VhdlEntity) {
    assert_eq!(entity.identifier, "name");
    assert!(entity.generics.is_empty());

    let expected = [
        ("clk", "in", "std_logic", None),
        (
            "data",
            "out",
            "std_logic_vector(11-1 downto 0)",
            Some("(11-1 downto 0)"),
        ),
        ("signal_data2", "in", "std_logic", None),
        ("data3", "in", "signal_type", None),
        ("data4_signal", "in", "std_logic", None),
        ("data5", "in", "type_signal", None),
        ("clk2", "in", "std_logic", None),
        (
            "data7",
            "out",
            "std_logic_vector(11-1 downto 0)",
            Some("(11-1 downto 0)"),
        ),
        ("signal_data8", "in", "std_logic", None),
        ("data9", "in", "signal_type", None),
        ("data10_signal", "in", "std_logic", None),
        ("data11", "in", "type_signal", None),
    ];
    assert_eq!(entity.ports.len(), expected.len());
    for (port, (identifier, mode, code, constraint)) in entity.ports.iter().zip(expected) {
        assert_eq!(port.identifier, identifier);
        assert_eq!(port.init_value, None);
        assert_eq!(port.mode.as_deref(), Some(mode));
        assert_eq!(port.subtype_indication.code, code);
        let type_mark = code.split('(').next().unwrap();
        assert_eq!(port.subtype_indication.type_mark, type_mark);
        assert_eq!(port.subtype_indication.constraint.as_deref(), constraint);
    }
}

const PORTS: &str = "\
entity name is
port (
    clk : in std_logic;
 \t data : out std_logic_vector(11-1 downto 0);
    signal_data2 : in std_logic;
\t  data3 :\tin signal_type;
    data4_signal : in\tstd_logic;
    data5\t: in type_signal;
\t\tsignal clk2 : in std_logic;
    signal\tdata7 : out std_logic_vector(11-1 downto 0);
    signal signal_data8 : in std_logic;
    signal\t data9 : in signal_type;
    signal data10_signal :\tin std_logic;\t
    signal \t data11 : in type_signal
";

#[test]
fn parsing_entity_with_ports() {
    let entity = parse_single_entity(&format!("{PORTS});\nend entity;\n"));
    check_entity_with_ports(&entity);
}

#[test]
fn parsing_entity_with_ports_and_trailing_semicolon() {
    let entity = parse_single_entity(&format!("{PORTS};);\nend entity;\n"));
    check_entity_with_ports(&entity);
}

#[test]
fn parsing_simple_package_body() {
    let design_file = parse("package body simple is\nbegin\nend package body;\n");
    assert_eq!(design_file.package_bodies.len(), 1);
    assert_eq!(design_file.package_bodies[0].identifier, "simple");
}

#[test]
fn parsing_simple_package() {
    let package = parse_single_package("package simple is\nend package;\n");
    assert_eq!(package.identifier, "simple");
}

#[test]
fn parsing_generic_package() {
    let package = parse_single_package(
        "\
package pkg is
  generic (c : integer;
           b : bit_vector(4-1 downto 0));
end package;
",
    );
    assert_eq!(package.identifier, "pkg");
}

#[test]
fn parsing_generic_package_instance() {
    for code in [
        "package instance_pkg is new work.generic_pkg;\n",
        "\n\npackage instance_pkg is\nnew work.generic_pkg;\n",
        "package instance_pkg is new work.generic_pkg\n        generic map (foo : boolean);\n",
    ] {
        assert_eq!(parse_single_package(code).identifier, "instance_pkg");
    }

    // An indented package instantiation is taken for a nested one and skipped.
    let design_file = parse(" package instance_pkg is new work.generic_pkg\n");
    assert!(design_file.packages.is_empty());
}

#[test]
fn parsing_context() {
    let context = parse_single_context(
        "\
context foo is
  library bar;
  use bar.bar_pkg.all;
end context;

context name1.is_identifier; -- Should be ignored
",
    );
    assert_eq!(context.identifier, "foo");

    let other_context = parse_single_context(
        "\
context identifier is
  library bar;
  use bar.bar_pkg.all;
end context identifier;
",
    );
    assert_eq!(other_context.identifier, "identifier");
}

#[test]
fn getting_component_instantiations_from_design_file() {
    let design_file = parse(
        r#"
entity top is
end entity;

architecture arch of top is
begin
    labelFoo : component foo
    generic map(WIDTH => 16)
    port map(clk => '1',
             rst => '0',
             in_vec => record_reg.input_signal,
             output => some_signal(UPPER_CONSTANT-1 downto LOWER_CONSTANT+1));

    label2Foo : foo2
    port map(clk => '1',
             rst => '0',
             output => "00");

    label3Foo : foo3 port map (clk, rst, X"A");

end architecture;

"#,
    );
    assert_eq!(component_names(&design_file), ["foo", "foo2", "foo3"]);
}

fn component_names(design_file: &VhdlDesignFile) -> Vec<&str> {
    design_file
        .component_instantiations
        .iter()
        .map(|instantiation| instantiation.component.as_str())
        .collect()
}

/// Parses `statements` as the statement part of an architecture.
fn parse_statements(statements: &str) -> VhdlDesignFile {
    parse(&format!(
        "architecture arch of top is\nbegin\n{statements}\nend architecture;\n"
    ))
}

#[test]
fn component_instantiation_with_extended_identifiers_and_special_characters() {
    let design_file = parse_statements(
        r#"
    \label 1\ : comp
    generic map (INIT => X"0123_ABCD", NAME => "a" & "b;c")
    port map (
        \^x\ => \sig:1\,
        b => ';',
        c => d(1) & e(0),
        f => g(1 to 2),
        h => 16#ff#
    );
"#,
    );
    assert_eq!(component_names(&design_file), ["comp"]);
}

#[test]
fn component_instantiation_with_library_and_package_prefix() {
    let design_file = parse_statements(
        "\
    g1 : unisim.vcomponents.GND port map (G => g1_out);
    g2 : unisim.vcomponents.gnd port map (G => g2_out);
",
    );
    let expected = VhdlComponentInstantiation {
        component: "gnd".to_owned(),
        library: Some("unisim".to_owned()),
        package: Some("vcomponents".to_owned()),
    };
    assert_eq!(
        design_file.component_instantiations,
        [expected.clone(), expected]
    );
    let component_references: Vec<&VhdlReference> = design_file
        .references
        .iter()
        .filter(|reference| reference.library == "unisim")
        .collect();
    assert_eq!(
        component_references,
        [&VhdlReference::new(
            ReferenceType::Package,
            "unisim",
            "vcomponents",
            Some("gnd")
        )]
    );
}

#[test]
fn component_instantiation_with_package_prefix() {
    let design_file = parse_statements("    u : pkg.comp port map (a => b);\n");
    assert_eq!(
        design_file.component_instantiations,
        [VhdlComponentInstantiation {
            component: "comp".to_owned(),
            library: None,
            package: Some("pkg".to_owned()),
        }]
    );
    assert!(design_file.references.is_empty());
}

#[test]
fn component_instantiation_with_whitespace_in_map_keywords() {
    let design_file = parse_statements(
        "\
    u1 : comp1 port   map (a => b);
    u2 : comp2 generic
    map (N => 1) port map (a => b);
",
    );
    assert_eq!(component_names(&design_file), ["comp1", "comp2"]);
}

#[test]
fn component_instantiation_without_maps_needs_component_keyword() {
    let design_file = parse(
        "\
architecture arch of top is
    signal s : comp;
begin
    u : component comp;
    v : component lib.pkg.other ;
end architecture;
",
    );
    assert_eq!(component_names(&design_file), ["comp", "other"]);
}

#[test]
fn component_keyword_before_extended_identifier() {
    let design_file = parse_statements(r"    \u 1\ : component\my comp\ port map (a => b);");
    assert_eq!(component_names(&design_file), [r"\my comp\"]);
}

#[test]
fn entity_instantiation_and_configuration_specification_are_not_components() {
    let design_file = parse(
        "\
architecture arch of top is
    for all : comp use entity work.e;
    for u2 : comp use entity work.e port map (a => b);
    for u3 : comp generic map (N => 2);
    for u4, \\u 5\\ : comp port map (a => c);
begin
    u : entity work.e port map (a => b);
    v : entity work.e(rtl) generic map (N => 1);
    w : configuration work.cfg port map (a => b);
end architecture;

configuration cfg of top is
    for arch
        for u6 : comp
            generic map (N => 3);
        end for;
    end for;
end configuration;
",
    );
    assert!(design_file.component_instantiations.is_empty());
}

#[test]
fn component_instantiations_with_and_without_maps_are_in_source_order() {
    let design_file = parse_statements(
        "\
    a : component x;
    b : y port map (q => r);
    c : component z;
",
    );
    assert_eq!(component_names(&design_file), ["x", "y", "z"]);
}

#[test]
fn component_instantiation_with_generic_and_port_map_is_found_once() {
    let design_file = parse_statements("    u : comp generic map (N => 1) port map (a => b);\n");
    assert_eq!(component_names(&design_file), ["comp"]);
}

#[test]
fn remove_comments_keeps_offsets() {
    assert_eq!(remove_comments(b"a\n-- foo  \nb"), b"a\n        \nb");
}

#[test]
fn two_adjacent_hyphens_in_a_literal() {
    let stimulus = br#"signal a : std_logic_vector(3 downto 0) := "----";"#;
    assert_eq!(remove_comments(stimulus), stimulus);
}

#[test]
fn external_identifier() {
    let design_file = parse(
        r"
entity standard_identifier is
  generic (
    -- Extended identifiers with parenthesis will be accepted if they are balanced.
    -- Otherwise they will interfere with finding the closing parenthesis to the
    -- generic clause. Same thing with port clause. This is an acceptable limitation
    -- for now.
    \foo(bar)\ : integer
    );
end entity;

entity non-standard-identifier is -- This entity won't be found because of illegal identifier pattern.
end package;

entity \extended-identifier\ is
end entity \extended-identifier\;

package \a.package\ is
end package \a.package\;
",
    );
    let names: Vec<_> = design_file
        .entities
        .iter()
        .map(|entity| entity.identifier.as_str())
        .collect();
    assert_eq!(names, ["standard_identifier", r"\extended-identifier\"]);
    assert_eq!(design_file.packages.len(), 1);
    assert_eq!(design_file.packages[0].identifier, r"\a.package\");
}

#[test]
fn unbalanced_port_clause_is_a_parse_error() {
    // Ported from `test_recovers_from_parse_error` in `test_project.py`.
    VhdlDesignFile::parse(b"entity foo is\n port (foo : in bit;\nend entity;\n").unwrap_err();
}

#[test]
fn latin1_identifiers_and_offsets() {
    // 0xC4 is 'Ä', and its lowercase form is 0xE4, 'ä'. Latin-1 bytes in comments don't change
    // offsets.
    let design_file =
        VhdlDesignFile::parse(b"-- \xFC\xFC\nentity a\xC4bc is\nend entity;\n").unwrap();
    assert_eq!(design_file.entities.len(), 1);
    assert_eq!(design_file.entities[0].identifier, "aäbc");
    assert_eq!(
        design_file.entities[0].range.start,
        Position { line: 2, column: 8 }
    );
}

#[test]
fn split_not_in_parentheses_handles_quotes() {
    let parts = split_not_in_parentheses(br#"a := ";"; b := f(x; y); c"#, b';');
    assert_eq!(
        parts,
        [&br#"a := ";""#[..], &b" b := f(x; y)"[..], &b" c"[..]]
    );
}

#[test]
fn translates_python_classes() {
    assert_eq!(
        translate_python_classes(r"a\s+[\s\w=]\."),
        format!(r"a[{SPACE_CLASS}]+[{SPACE_CLASS}{WORD_CLASS}=]\.")
    );
}

/// References keep the spelling of the unit's name, including the backslashes of an extended
/// identifier.
///
/// A SystemVerilog module or package is found by the case of its name.
#[test]
fn references_keep_the_spelling_of_the_unit() {
    let design_file = parse(
        "\
library Lib;
use Lib.Types_Pkg.all, Lib.\\My Pkg\\.Item;
context Lib.Ctx;
architecture a of top is
begin
  u1 : entity Work.Counter(rtl);
  u2 : entity work.\\Fifo\\;
end;
",
    );
    let spellings: Vec<(ReferenceType, &str, &str)> = design_file
        .references
        .iter()
        .map(|reference| {
            (
                reference.reference_type,
                reference.design_unit.as_str(),
                reference.spelling.as_str(),
            )
        })
        .collect();
    assert_eq!(
        spellings,
        [
            (ReferenceType::Package, "types_pkg", "Types_Pkg"),
            (ReferenceType::Package, r"\my pkg\", r"\My Pkg\"),
            (ReferenceType::Context, "ctx", "Ctx"),
            (ReferenceType::Entity, "counter", "Counter"),
            (ReferenceType::Entity, r"\fifo\", r"\Fifo\"),
        ]
    );
}

#[test]
fn declared_names_of_packages_contexts_and_bodies() {
    let design_file = parse(
        "\
package Cfg_Pkg is
end package;
package body Cfg_Pkg is
end package body;
context \\My Ctx\\ is
end context;
",
    );
    assert_eq!(design_file.packages[0].declared_name, "Cfg_Pkg");
    assert_eq!(design_file.package_bodies[0].declared_name, "Cfg_Pkg");
    assert_eq!(design_file.contexts[0].declared_name, r"\My Ctx\");
}

/// Component declarations are found with their spelling.
///
/// The `component` keyword of an instantiation or of `end component` doesn't start a declaration.
#[test]
fn component_declarations_are_found_with_their_spelling() {
    let design_file = parse(
        "\
package comps is
  component Counter is
    port (q : out bit);
  end component Counter;
  component \\Fifo\\
    generic (n : natural);
  end component;
end package;
architecture a of top is
  component Leaf end component;
begin
  u1 : component Counter port map (q => q);
  u2 : component leaf;
end;
",
    );
    let declarations: Vec<(&str, &str)> = design_file
        .component_declarations
        .iter()
        .map(|declaration| {
            (
                declaration.identifier.as_str(),
                declaration.declared_name.as_str(),
            )
        })
        .collect();
    assert_eq!(
        declarations,
        [
            ("counter", "Counter"),
            (r"\fifo\", r"\Fifo\"),
            ("leaf", "Leaf")
        ]
    );
    assert_eq!(component_names(&design_file), ["counter", "leaf"]);
}

/// A selected name `lib.pkg.x` outside a use clause is a reference if `lib` is `work` or a library
/// of a library clause.
///
/// Each unit gets one such reference, and none if a use clause names it.
/// A name that continues another name isn't a reference.
#[test]
fn selected_names_of_libraries_are_references() {
    let design_file = parse(
        "\
library Lib1;
use lib1.used.all;
architecture a of top is
  constant w : natural := Work.Cfg_Pkg.Width + work.cfg_pkg.depth;
  signal s : lib1.Types.word_t;
  signal t : lib1.used.word_t;
  signal u : other.pkg.word_t;
  signal v : natural := r.lib1.x.y + rec.field.sub;
begin
end;
",
    );
    let selected: Vec<(&str, &str, Option<&str>, &str)> = design_file
        .references
        .iter()
        .filter(|reference| reference.reference_type == ReferenceType::SelectedName)
        .map(|reference| {
            (
                reference.library.as_str(),
                reference.design_unit.as_str(),
                reference.name_within.as_deref(),
                reference.spelling.as_str(),
            )
        })
        .collect();
    assert_eq!(
        selected,
        [
            ("work", "cfg_pkg", Some("width"), "Cfg_Pkg"),
            ("lib1", "types", Some("word_t"), "Types"),
        ]
    );
}

fn binding(library: Option<&str>, entity: &str, architecture: Option<&str>) -> VhdlVunitBinding {
    VhdlVunitBinding {
        library: library.map(str::to_owned),
        entity: entity.to_owned(),
        spelling: entity.to_owned(),
        architecture: architecture.map(str::to_owned),
    }
}

fn vunit_references(design_file: &VhdlDesignFile) -> Vec<(&str, &str)> {
    design_file
        .references
        .iter()
        .filter(|reference| reference.reference_type == ReferenceType::VerificationUnit)
        .map(|reference| (reference.library.as_str(), reference.design_unit.as_str()))
        .collect()
}

/// Verification units of each type are found with their names and bindings.
///
/// The labels of an instance path aren't part of a binding.
#[test]
fn verification_units_and_their_bindings() {
    let design_file = parse(
        "\
library rtl_lib;
vunit plain (fifo) {
  assert always a;
}
vprop with_arch (Fifo(RTL)) { }
vmode default { default clock is rising_edge(clk); }
vunit selected (rtl_lib.fifo(rtl)) { }
vunit library_prefix (rtl_lib.fifo) { }
vunit work_prefix (work.fifo.u_ram) { }
vunit path (tb.dut.u_fifo) { }
vunit path_with_arch (tb(sim)/dut) { }
vunit formals (boolean b) { }
vunit \\Odd Name\\ (fifo) { }
",
    );
    let units: Vec<(VhdlVunitKind, &str, Option<VhdlVunitBinding>)> = design_file
        .verification_units
        .iter()
        .map(|unit| (unit.kind, unit.identifier.as_str(), unit.binding.clone()))
        .collect();
    let with_spelling = |mut binding: VhdlVunitBinding, spelling: &str| {
        binding.spelling = spelling.to_owned();
        binding
    };
    assert_eq!(
        units,
        [
            (
                VhdlVunitKind::Vunit,
                "plain",
                Some(binding(None, "fifo", None))
            ),
            (
                VhdlVunitKind::Vprop,
                "with_arch",
                Some(with_spelling(binding(None, "fifo", Some("rtl")), "Fifo"))
            ),
            (VhdlVunitKind::Vmode, "default", None),
            (
                VhdlVunitKind::Vunit,
                "selected",
                Some(binding(Some("rtl_lib"), "fifo", Some("rtl")))
            ),
            (
                VhdlVunitKind::Vunit,
                "library_prefix",
                Some(binding(Some("rtl_lib"), "fifo", None))
            ),
            (
                VhdlVunitKind::Vunit,
                "work_prefix",
                Some(binding(Some("work"), "fifo", None))
            ),
            (
                VhdlVunitKind::Vunit,
                "path",
                Some(binding(None, "tb", None))
            ),
            (
                VhdlVunitKind::Vunit,
                "path_with_arch",
                Some(binding(None, "tb", Some("sim")))
            ),
            (VhdlVunitKind::Vunit, "formals", None),
            (
                VhdlVunitKind::Vunit,
                "\\odd name\\",
                Some(binding(None, "fifo", None))
            ),
        ]
    );
    assert_eq!(design_file.verification_units[1].declared_name, "with_arch");
    assert_eq!(
        design_file.verification_units[9].declared_name,
        "\\Odd Name\\"
    );
    assert_eq!(
        design_file.verification_units[0].range.start,
        Position::new(2, 7)
    );
}

/// The inherit specifications at the start of a unit's items are references to units.
///
/// They may be `nontransitive` and may name several units, and a simple name refers to `work`.
#[test]
fn inherit_specifications_are_references() {
    let design_file = parse(
        "\
vunit checks (fifo) {
  inherit common, lib.shared;
  nontransitive inherit Extra;
  assert always a;
  signal inherit_me : bit;
}
vunit other {
  inherit work.base;
}
",
    );
    assert_eq!(
        vunit_references(&design_file),
        [
            ("work", "common"),
            ("lib", "shared"),
            ("work", "extra"),
            ("work", "base")
        ]
    );
    let extra = design_file
        .references
        .iter()
        .find(|reference| reference.design_unit == "extra")
        .unwrap();
    assert_eq!(extra.spelling, "Extra");
}

/// Each `use vunit` of a configuration is a reference to a unit, but a clause `use vunit_lib.x`
/// isn't.
#[test]
fn use_vunit_in_configurations_is_a_reference() {
    let design_file = parse(
        "\
library vunit_lib;
use vunit_lib.run_pkg.all;
configuration cfg of tb is
  use vunit work.tb_checks, lib.more;
  for sim
    for dut : fifo
      use entity work.fifo(rtl);
      use vunit fifo_checks;
    end for;
  end for;
end configuration;
",
    );
    assert_eq!(
        vunit_references(&design_file),
        [
            ("work", "tb_checks"),
            ("lib", "more"),
            ("work", "fifo_checks")
        ]
    );
    assert!(design_file.verification_units.is_empty());
}

/// Verification units in comments aren't found, because the parser blanks out comments.
#[test]
fn verification_units_in_comments_are_not_found() {
    let design_file = parse("-- vunit checks (fifo) {\n-- }\n");
    assert!(design_file.verification_units.is_empty());
}

/// The parser accepts the interface declarations of VHDL-2019.
///
/// These are mode view indications, unspecified types, and a `;` after the last declaration.
#[test]
fn ports_of_vhdl_2019() {
    let entity = parse_single_entity(
        "entity e is
  generic (type t; n : natural := 1;);
  port (
    a : view v;
    b : view lib.pkg.v of work.pkg.rec;
    c : view (v) of rec_array(0 to 3);
    signal d : view v of rec;
    f : type is <>;
    g : in type is (<>);
    h : view (3 downto 0);
    i : view;
    j : out std_logic;
  );
end;
",
    );
    let ports: Vec<_> = entity
        .ports
        .iter()
        .map(|port| {
            let subtype = &port.subtype_indication;
            (
                port.identifier.as_str(),
                port.mode.as_deref(),
                subtype.code.as_str(),
                subtype.type_mark.as_str(),
            )
        })
        .collect();
    assert_eq!(
        ports,
        [
            ("a", Some("view"), "v", "v"),
            ("b", Some("view"), "work.pkg.rec", "work"),
            ("c", Some("view"), "rec_array(0 to 3)", "rec_array"),
            ("d", Some("view"), "rec", "rec"),
            ("f", None, "type is <>", "type"),
            ("g", Some("in"), "type is (<>)", "type"),
            // In VHDL-2008, `view` can be the name of a type.
            ("h", None, "view (3 downto 0)", "view"),
            ("i", None, "view", "view"),
            ("j", Some("out"), "std_logic", "std_logic"),
        ]
    );
}

/// In VHDL-2019, `end` closes a component declaration even without `component`.
#[test]
fn component_declarations_that_end_without_component() {
    let design_file = parse(
        "package p is
  component c is
    port (a : in bit);
  end;
  component d is
  end d;
  constant x : integer := 0;
end package;
",
    );
    assert_eq!(design_file.packages.len(), 1);
    let names: Vec<_> = design_file
        .component_declarations
        .iter()
        .map(|component| component.identifier.as_str())
        .collect();
    assert_eq!(names, ["c", "d"]);
}
