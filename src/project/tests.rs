// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Tests ported from `tests/unit/test_project.py`, and tests for SystemVerilog and PSL.
//!
//! The upstream tests mark a file as recompiled, and then check which other files need to be
//! recompiled.
//! Here, `assert_compiles` checks the dependency graph and the compile order directly.
//! The tests of recompilation are in the `compile` module.

use super::*;
use crate::diagnostics::Position;
use crate::diagnostics::Severity;
use crate::test_support::add_sv;
use crate::test_support::add_vhdl;

struct TestProject {
    project: Project,
}

impl TestProject {
    fn new() -> Self {
        Self {
            project: Project::new(),
        }
    }

    fn add_library(&mut self, name: &str) -> LibraryId {
        self.project
            .add_library(name, VhdlStandard::Vhdl2008, None)
            .unwrap()
    }

    fn add(&mut self, library: &str, path: &str, code: &str) -> FileId {
        add_vhdl(&mut self.project, library, Utf8Path::new(path), code)
    }

    fn compile_order(&self) -> Vec<FileId> {
        self.project.compile_order(None).files.unwrap()
    }

    fn compile_order_of(&self, targets: &[FileId]) -> Vec<FileId> {
        self.project.compile_order(Some(targets)).files.unwrap()
    }

    fn depends_on(&self, dependent: FileId, dependency: FileId, implementation: bool) -> bool {
        self.project
            .dependency_graph(implementation)
            .graph
            .dependents([dependency])
            .contains(&dependent)
    }

    /// Checks that `before` depends on `dependency`, and that `dependency` is compiled first.
    fn assert_compiles(&self, dependency: FileId, before: FileId) {
        assert!(
            self.depends_on(before, dependency, false),
            "{} doesn't depend on {}",
            self.project.file(before).path,
            self.project.file(dependency).path
        );
        let order = self.compile_order();
        let position = |id| order.iter().position(|&other| other == id).unwrap();
        assert!(position(dependency) < position(before));
    }

    fn assert_not_compiles(&self, dependency: FileId, before: FileId) {
        assert!(!self.depends_on(before, dependency, false));
    }

    fn library(&self, name: &str) -> &Library {
        self.project
            .library(self.project.find_library(name).unwrap())
    }

    fn architecture_names(&self, library: &str, entity: &str) -> Vec<(String, String)> {
        self.library(library)
            .architectures(entity)
            .iter()
            .map(|(name, file)| (name.clone(), self.project.file(*file).path.to_string()))
            .collect()
    }

    fn diagnostic_messages(&self) -> Vec<String> {
        self.project
            .diagnostics()
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    fn add_sv(&mut self, library: &str, path: &str, code: &str) -> FileId {
        add_sv(&mut self.project, library, Utf8Path::new(path), code)
    }

    /// The names of the SystemVerilog dependencies of `library`, after a call of
    /// [`Project::finish`].
    fn sv_dependencies(&self, library: &str) -> Vec<&str> {
        self.library(library)
            .sv_dependencies()
            .map(|dependency| self.project.library(dependency).name.as_str())
            .collect()
    }

    fn set_sv_libraries(&mut self, library: &str, names: &[&str]) {
        let id = self.project.find_library(library).unwrap();
        let mut options = self.project.library(id).options.clone();
        options.sv_libraries = Some(names.iter().map(|&name| name.to_owned()).collect());
        self.project.set_library_options(id, options);
    }
}

fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|&(first, second)| (first.to_owned(), second.to_owned()))
        .collect()
}

fn three_file_project() -> (TestProject, [FileId; 3]) {
    let mut test = TestProject::new();
    test.add_library("lib");
    let file1 = test.add(
        "lib",
        "file1.vhd",
        "\
entity module1 is
end entity;

architecture arch of module1 is
begin
  report \"Updated\";
end architecture;
",
    );
    let file2 = test.add(
        "lib",
        "file2.vhd",
        "\
entity module2 is
end entity;

architecture arch of module2 is
begin
  module1_inst : entity lib.module1;
end architecture;
",
    );
    let file3 = test.add(
        "lib",
        "file3.vhd",
        "\
entity module3 is
end entity;

architecture arch of module3 is
begin
  module1_inst : entity work.module2;
end architecture;
",
    );
    (test, [file1, file2, file3])
}

#[test]
fn parses_entity_architecture() {
    let mut test = TestProject::new();
    test.add_library("lib");
    // The architecture is added before the entity, to test that they are still found to belong
    // together.
    test.add(
        "lib",
        "file2.vhd",
        "architecture arch3 of foo is\nbegin\nend architecture;\n",
    );
    let file1 = test.add(
        "lib",
        "file1.vhd",
        "\
entity foo is
end entity;

architecture arch of foo is
begin
end architecture;

architecture arch2 of foo is
begin
end architecture;
",
    );
    assert_eq!(
        test.library("lib").primary_unit("foo"),
        Some(PrimaryUnit {
            kind: UnitKind::Entity,
            file: file1
        })
    );
    assert_eq!(
        test.architecture_names("lib", "foo"),
        pairs(&[
            ("arch3", "file2.vhd"),
            ("arch", "file1.vhd"),
            ("arch2", "file1.vhd"),
        ])
    );

    test.add(
        "lib",
        "file3.vhd",
        "architecture arch4 of foo is\nbegin\nend architecture;\n",
    );
    assert_eq!(test.architecture_names("lib", "foo").len(), 4);
    let units = &test.project.file(file1).design_units;
    assert_eq!(units[1].kind, UnitKind::Architecture);
    assert_eq!(units[1].primary_unit.as_deref(), Some("foo"));
}

#[test]
fn parses_package() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let file = test.add(
        "lib",
        "file1.vhd",
        "\
package foo is
end package;

package body foo is
begin
end package body;
",
    );
    let library = test.library("lib");
    assert_eq!(library.primary_unit("foo").unwrap().kind, UnitKind::Package);
    assert_eq!(library.package_body("foo"), Some(file));
}

#[test]
fn unparsed_file_has_no_design_units() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let file = test.add(
        "lib",
        "file.vhd",
        "entity foo is\n port (foo : in bit;\nend entity;\n",
    );
    assert!(test.project.file(file).design_units.is_empty());
}

#[test]
fn finds_entity_instantiation_dependencies() {
    let (test, [file1, file2, file3]) = three_file_project();
    test.assert_compiles(file1, file2);
    test.assert_compiles(file2, file3);
}

#[test]
fn primary_with_same_name_in_multiple_libraries_secondary_dependency() {
    let mut test = TestProject::new();
    test.add_library("lib1");
    test.add_library("lib2");
    let foo_arch = test.add(
        "lib1",
        "foo_arch.vhd",
        "architecture arch of foo is\nbegin\nend architecture;\n",
    );
    let foo1_ent = test.add(
        "lib1",
        "foo1_ent.vhd",
        "entity foo is\nport (signal bar : boolean);\nend entity;\n",
    );
    test.add("lib2", "foo2_ent.vhd", "entity foo is\nend entity;\n");
    test.assert_compiles(foo1_ent, foo_arch);
}

#[test]
fn finds_entity_architecture_dependencies() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let entity = test.add("lib", "entity.vhd", "entity foo is\nend entity;\n");
    let arch1 = test.add(
        "lib",
        "arch1.vhd",
        "architecture arch1 of foo is\nbegin\nend architecture;\n",
    );
    let arch2 = test.add(
        "lib",
        "arch2.vhd",
        "architecture arch2 of foo is\nbegin\nend architecture;\n",
    );
    test.assert_compiles(entity, arch1);
    test.assert_compiles(entity, arch2);
}

#[test]
fn finds_package_dependencies() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let package = test.add("lib", "package.vhd", "package foo is\nend package;\n");
    let body = test.add(
        "lib",
        "body.vhd",
        "package body foo is\nbegin\nend package body;\n",
    );
    test.assert_compiles(package, body);
}

fn module_package_and_body(add_body: bool) -> (TestProject, FileId, Option<FileId>, FileId) {
    let mut test = TestProject::new();
    test.add_library("lib");
    let package = test.add("lib", "package.vhd", "package pkg is\nend package;\n");
    let body = add_body.then(|| {
        test.add(
            "lib",
            "body.vhd",
            "package body pkg is\nbegin\nend package body;\n",
        )
    });
    test.add_library("lib2");
    let module = test.add(
        "lib2",
        "module.vhd",
        "\
library lib;
use lib.pkg.all;

entity module is
end entity;

architecture arch of module is
begin
end architecture;
",
    );
    (test, package, body, module)
}

#[test]
fn finds_use_package_dependencies() {
    let (test, package, body, module) = module_package_and_body(true);
    let body = body.unwrap();
    test.assert_compiles(package, body);
    test.assert_compiles(package, module);
    test.assert_not_compiles(body, module);
}

#[test]
fn finds_extra_package_body_dependencies() {
    // Upstream adds these with `depend_on_package_body`. Here, they are implementation
    // dependencies.
    let (test, package, body, module) = module_package_and_body(true);
    let body = body.unwrap();
    assert!(test.depends_on(body, package, true));
    assert!(test.depends_on(module, body, true));
    assert!(test.depends_on(module, package, true));
}

#[test]
fn package_can_have_no_body() {
    let (test, package, _, module) = module_package_and_body(false);
    test.assert_compiles(package, module);
    assert!(test.depends_on(module, package, true));
}

#[test]
fn finds_use_package_dependencies_case_insensitive() {
    for (library_clause, use_clause) in [("lib", "Lib"), ("Lib", "lib"), ("LIB", "Lib")] {
        let mut test = TestProject::new();
        test.add_library("Lib");
        let package = test.add(
            "Lib",
            "package.vhd",
            "package pkg is\nend package;\n\npackage body PKG is\nbegin\nend package body;\n",
        );
        test.add_library("lib2");
        let module = test.add(
            "lib2",
            "module.vhd",
            &format!("library {library_clause};\nuse {use_clause}.PKG.all;\n"),
        );
        test.assert_compiles(package, module);
    }
}

#[test]
fn error_on_case_insensitive_library_name_conflict() {
    let mut test = TestProject::new();
    test.add_library("Lib");
    let error = test
        .project
        .add_library("lib", VhdlStandard::Vhdl2008, None)
        .unwrap_err();
    assert_eq!(
        error,
        LibraryError::Duplicate {
            name: "lib".to_owned(),
            existing: "Lib".to_owned(),
        }
    );
}

/// Extended library names that differ only in case are rejected.
///
/// VHDL distinguishes them, but the dependency scan converts the VHDL text to lowercase, and so
/// can't tell which library a clause names.
#[test]
fn error_on_extended_library_names_that_differ_in_case() {
    let mut test = TestProject::new();
    test.add_library(r"\Lib\");
    let error = test
        .project
        .add_library(r"\lib\", VhdlStandard::Vhdl2008, None)
        .unwrap_err();
    assert_eq!(
        error,
        LibraryError::CaseOnly {
            name: r"\lib\".to_owned(),
            existing: r"\Lib\".to_owned(),
        }
    );
    // The basic identifier `Lib` names another library.
    test.add_library("Lib");
    assert_ne!(
        test.project.find_library("lib"),
        test.project.find_library(r"\Lib\")
    );
    assert_eq!(test.project.find_library(r"\lib\"), None);
    for invalid in ["a-b", r"\lib", "work"] {
        assert!(
            test.project
                .add_library(invalid, VhdlStandard::Vhdl2008, None)
                .is_err(),
            "{invalid}"
        );
    }
}

/// A library clause and a use clause find a library whose name is an extended identifier or has a
/// Latin-1 letter.
///
/// The dependency scan reads both clauses in lowercase.
#[test]
fn finds_extended_and_latin1_libraries() {
    for library in [r"\My Lib\", "\u{c4}Lib"] {
        let mut test = TestProject::new();
        test.add_library(library);
        let package = test.add(library, "package.vhd", "package pkg is\nend package;\n");
        test.add_library("user");
        // The file is encoded in Latin-1, as VHDL files are.
        let code =
            format!("library {library};\nuse {library}.PKG.all;\nentity e is\nend entity;\n");
        let code: Vec<u8> = code
            .chars()
            .map(|character| u8::try_from(u32::from(character)).unwrap())
            .collect();
        let user = test.project.find_library("user").unwrap();
        let module = test.project.add_source_file(
            user,
            Utf8Path::new("module.vhd"),
            None,
            ContentHash::of(&code),
            VhdlDesignFile::parse(&code).ok().map(Arc::new),
        );
        test.assert_compiles(package, module);
    }
}

#[test]
fn error_on_adding_duplicate_library() {
    let mut test = TestProject::new();
    test.add_library("lib");
    test.project
        .add_library("lib", VhdlStandard::Vhdl2008, None)
        .unwrap_err();
}

#[test]
fn error_on_work_library() {
    let mut test = TestProject::new();
    assert_eq!(
        test.project
            .add_library("Work", VhdlStandard::Vhdl2008, None),
        Err(LibraryError::Work)
    );
}

#[test]
fn package_instantiation_dependencies_on_generic_package() {
    let mut test = TestProject::new();
    test.add_library("pkg_lib");
    let pkg = test.add("pkg_lib", "pkg.vhd", "package pkg is\nend package;\n");
    test.add_library("lib");
    let ent = test.add(
        "lib",
        "ent.vhd",
        "\
library pkg_lib;

entity ent is
end entity;

architecture a of ent is
   package pkg_inst is new pkg_lib.pkg;
begin
end architecture;
",
    );
    test.assert_compiles(pkg, ent);
}

#[test]
fn package_instantiation_dependencies_on_instantiated_package() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let generic_pkg = test.add(
        "lib",
        "generic_pkg.vhd",
        "package generic_pkg is\n  generic (foo : boolean);\nend package;\n",
    );
    let instance_pkg = test.add(
        "lib",
        "instance_pkg.vhd",
        "package instance_pkg is new work.generic_pkg\n  generic map (foo => false);\n",
    );
    let user = test.add("lib", "user.vhd", "use work.instance_pkg;\n");
    test.assert_compiles(generic_pkg, instance_pkg);
    test.assert_compiles(instance_pkg, user);
}

#[test]
fn finds_context_dependencies() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let context = test.add("lib", "context.vhd", "context foo is\nend context;\n");
    test.add_library("lib2");
    let module = test.add(
        "lib2",
        "module.vhd",
        "\
library lib;
context lib.foo;

entity module is
end entity;

architecture arch of module is
begin
end architecture;
",
    );
    test.assert_compiles(context, module);
}

#[test]
fn finds_configuration_dependencies() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let cfg = test.add(
        "lib",
        "cfg.vhd",
        "configuration cfg of ent is\nend configuration;\n",
    );
    let ent = test.add("lib", "ent.vhd", "entity ent is\nend entity;\n");
    let ent_a1 = test.add(
        "lib",
        "ent_a1.vhd",
        "architecture a1 of ent is\nbegin\nend architecture;\n",
    );
    let ent_a2 = test.add(
        "lib",
        "ent_a2.vhd",
        "architecture a2 of ent is\nbegin\nend architecture;\n",
    );
    test.assert_compiles(ent, cfg);
    test.assert_compiles(ent_a1, cfg);
    test.assert_compiles(ent_a2, cfg);
}

#[test]
fn finds_configuration_reference_dependencies() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let cfg = test.add(
        "lib",
        "cfg.vhd",
        "configuration cfg of ent is\nend configuration;\n",
    );
    test.add("lib", "ent.vhd", "entity ent is\nend entity;\n");
    test.add(
        "lib",
        "ent_a.vhd",
        "architecture a of ent is\nbegin\nend architecture;\n",
    );
    let top = test.add(
        "lib",
        "top.vhd",
        "\
entity top is
end entity;

architecture a of top is
   for inst : comp use configuration work.cfg;
begin
   inst : comp;
end architecture;
",
    );
    test.assert_compiles(cfg, top);
}

fn entity_with_two_architectures() -> TestProject {
    let mut test = TestProject::new();
    test.add_library("lib");
    test.add("lib", "ent.vhd", "entity ent is\nend entity;\n");
    test.add(
        "lib",
        "ent_a1.vhd",
        "architecture a1 of ent is\nbegin\nend architecture;\n",
    );
    test.add(
        "lib",
        "ent_a2.vhd",
        "architecture a2 of ent is\nbegin\nend architecture;\n",
    );
    test
}

#[test]
fn specific_architecture_reference_dependencies() {
    let mut test = entity_with_two_architectures();
    let ent_a1 = test
        .library("lib")
        .file(Utf8Path::new("ent_a1.vhd"))
        .unwrap();
    let ent_a2 = test
        .library("lib")
        .file(Utf8Path::new("ent_a2.vhd"))
        .unwrap();
    let top1 = test.add(
        "lib",
        "top1.vhd",
        "\
entity top1 is
end entity;

architecture a of top1 is
begin
  inst : entity work.ent(a1);
end architecture;
",
    );
    let top2 = test.add(
        "lib",
        "top2.vhd",
        "\
entity top2 is
end entity;

architecture a of top2 is
  for inst : comp use entity work.ent(a2);
begin
  inst : comp;
end architecture;
",
    );
    test.assert_compiles(ent_a1, top1);
    test.assert_compiles(ent_a2, top2);
    test.assert_not_compiles(ent_a2, top1);
}

#[test]
fn error_on_ambiguous_architecture() {
    let mut test = entity_with_two_architectures();
    let top = test.add(
        "lib",
        "top.vhd",
        "\
entity top is
end entity;

architecture a of top is
begin
  inst1 : entity work.ent;
  inst2 : entity work.ent;
end architecture;
",
    );
    // The error is reported once, although `ent` is instantiated twice.
    let analysis = test.project.dependency_graph(false);
    assert_eq!(analysis.diagnostics.len(), 1);
    let diagnostic = &analysis.diagnostics[0];
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(diagnostic.file.as_deref(), Some(Utf8Path::new("top.vhd")));
    assert!(diagnostic.message.contains("lib.ent"));
    assert!(diagnostic.message.contains("a1 (ent_a1.vhd)"));

    // The ordering still works, and the compile order reports the error.
    let order = test.project.compile_order(Some(&[top]));
    assert_eq!(order.diagnostics.len(), 1);
    assert_eq!(order.files.unwrap().len(), 4);

    // With implementation dependencies, the file depends on all architectures, so nothing is
    // ambiguous.
    assert!(test.project.dependency_graph(true).diagnostics.is_empty());
}

#[test]
fn work_library_reference_non_lower_case() {
    let mut test = TestProject::new();
    test.add_library("UPPER");
    test.add("UPPER", "ent.vhd", "entity ent is\nend entity;\n");
    let ent_a1 = test.add(
        "UPPER",
        "ent_a1.vhd",
        "architecture a1 of ent is\nbegin\nend architecture;\n",
    );
    let top1 = test.add(
        "UPPER",
        "top1.vhd",
        "\
entity top1 is
end entity;

architecture a of top1 is
begin
  inst : entity work.ent(a1);
end architecture;
",
    );
    test.assert_compiles(ent_a1, top1);
    // References contain the lowercase names of libraries, because the dependency scan reads VHDL
    // in lowercase.
    assert_eq!(test.project.file(top1).dependencies[0].library, "upper");
}

#[test]
fn multiple_identical_file_names_with_different_path_in_same_library() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let a_foo = test.add("lib", "a/foo.vhd", "entity a_foo is\nend entity;\n");
    let b_foo = test.add("lib", "b/foo.vhd", "entity b_foo is\nend entity;\n");
    assert_ne!(a_foo, b_foo);
    assert_eq!(test.compile_order(), [a_foo, b_foo]);
    assert!(test.project.diagnostics().is_empty());
}

#[test]
fn duplicate_file_is_added_once() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let file1 = test.add("lib", "file.vhd", "entity foo is end entity;");
    let file2 = test.add("lib", "file.vhd", "entity foo is end entity;");
    assert_eq!(file1, file2);
    assert_eq!(test.project.files().len(), 1);
    assert!(test.project.diagnostics().is_empty());
}

fn check_warning_on_duplicate(setup: &[(&str, &str)], code: &str, expected: &str) {
    let mut test = TestProject::new();
    test.add_library("lib");
    for &(path, setup_code) in setup {
        test.add("lib", path, setup_code);
    }
    test.add("lib", "file.vhd", code);
    assert!(test.project.diagnostics().is_empty());
    test.add("lib", "file_copy.vhd", code);
    let messages = test.diagnostic_messages();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].starts_with("file_copy.vhd:"), "{}", messages[0]);
    assert!(messages[0].ends_with(expected), "{}", messages[0]);
}

#[test]
fn warning_on_duplicate_entity() {
    check_warning_on_duplicate(
        &[],
        "entity ent is\nend entity;\n",
        "warning: entity 'ent' previously defined in file.vhd",
    );
}

#[test]
fn warning_on_duplicate_package() {
    check_warning_on_duplicate(
        &[],
        "package pkg is\nend package;\n",
        "warning: package 'pkg' previously defined in file.vhd",
    );
}

#[test]
fn warning_on_duplicate_configuration() {
    check_warning_on_duplicate(
        &[],
        "configuration cfg of ent is\nend configuration;\n",
        "warning: configuration 'cfg' previously defined in file.vhd",
    );
}

#[test]
fn warning_on_duplicate_package_body() {
    check_warning_on_duplicate(
        &[("pkg.vhd", "package pkg is\nend package;\n")],
        "package body pkg is\nend package bodY;\n",
        "warning: package body 'pkg' previously defined in file.vhd",
    );
}

#[test]
fn warning_on_duplicate_architecture() {
    check_warning_on_duplicate(
        &[
            ("ent.vhd", "entity ent is\nend entity;\n"),
            (
                "arch.vhd",
                "architecture a_no_duplicate of ent is\nbegin\nend architecture;\n",
            ),
        ],
        "architecture a of ent is\nbegin\nend architecture;\n",
        "warning: architecture 'a' previously defined in file.vhd",
    );
}

#[test]
fn warning_on_duplicate_context() {
    check_warning_on_duplicate(
        &[],
        "context ctx is\nend context;\n",
        "warning: context 'ctx' previously defined in file.vhd",
    );
}

#[test]
fn finds_component_instantiation_dependencies() {
    let mut test = TestProject::new();
    test.add_library("toplib");
    let top = test.add(
        "toplib",
        "top.vhd",
        "\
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
             output => \"00\");
end architecture;
",
    );
    let comp1 = test.add("toplib", "comp1.vhd", "entity foo is\nend entity;\n");
    let comp2 = test.add(
        "toplib",
        "comp2.vhd",
        "entity foo2 is\nend entity;\n\narchitecture arch of foo2 is\nbegin\nend architecture;\n",
    );
    let comp1_arch = test.add(
        "toplib",
        "comp1_arch.vhd",
        "architecture arch of foo is\nbegin\nend architecture;\n",
    );
    let components: Vec<&str> = test
        .project
        .file(top)
        .component_instantiations()
        .iter()
        .map(|instantiation| instantiation.component.as_str())
        .collect();
    assert_eq!(components, ["foo", "foo2"]);
    let order = test.compile_order_of(&[top]);
    assert!(order.contains(&comp1));
    assert!(order.contains(&comp1_arch));
    assert!(order.contains(&comp2));
    // Component instantiations don't affect the compile order.
    test.assert_not_compiles(comp1, top);
}

#[test]
fn minimal_file_set_without_target() {
    let (test, files) = three_file_project();
    assert_eq!(test.compile_order(), files);
    let all: Vec<FileId> = test.project.files().map(|(id, _)| id).collect();
    assert_eq!(test.compile_order_of(&all), files);
}

#[test]
fn minimal_file_set_with_target() {
    let (test, [file1, file2, file3]) = three_file_project();
    assert_eq!(test.compile_order_of(&[file2]), [file1, file2]);
    // Indirect dependencies are included.
    assert_eq!(test.compile_order_of(&[file3]), [file1, file2, file3]);
}

#[test]
fn compile_order_keeps_insertion_order_for_independent_files() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let user = test.add("lib", "user.vhd", "use work.pkg.all;\nentity user is end;");
    let other = test.add("lib", "other.vhd", "entity other is end;");
    let pkg = test.add("lib", "pkg.vhd", "package pkg is end;");
    assert_eq!(test.compile_order(), [other, pkg, user]);
}

#[test]
fn compiles_same_file_into_different_libraries() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let other_pkg = test.add(
        "lib",
        "other_pkg.vhd",
        "package other_pkg is\nend package other_pkg;\n",
    );
    let mut pkgs = Vec::new();
    let mut second_pkgs = Vec::new();
    for lib in ["lib1", "lib2"] {
        test.add_library(lib);
        pkgs.push(test.add(
            lib,
            "pkg.vhd",
            "library lib;\nuse lib.other_pkg.all;\n\npackage pkg is\nend package pkg;\n",
        ));
        second_pkgs.push(test.add(
            lib,
            &format!("{lib}_pkg.vhd"),
            "use work.pkg.all;\n\npackage second_pkg is\nend package second_pkg;\n",
        ));
    }
    assert_ne!(pkgs[0], pkgs[1]);
    assert_eq!(test.compile_order().len(), 5);
    test.assert_compiles(other_pkg, pkgs[0]);
    test.assert_compiles(other_pkg, pkgs[1]);
    test.assert_compiles(pkgs[0], second_pkgs[0]);
    test.assert_compiles(pkgs[1], second_pkgs[1]);
    test.assert_not_compiles(pkgs[0], second_pkgs[1]);
}

#[test]
fn circular_dependencies_cause_error() {
    let mut test = TestProject::new();
    test.add_library("lib");
    test.add(
        "lib",
        "ent1.vhd",
        "\
entity ent1 is
end ent1;

architecture arch of ent1 is
begin
   ent2_inst : entity work.ent2;
end architecture;
",
    );
    test.add(
        "lib",
        "ent2.vhd",
        "\
entity ent2 is
end ent2;

architecture arch of ent2 is
begin
   ent1_inst : entity work.ent1;
end architecture;
",
    );
    let order = test.project.compile_order(None);
    order.files.unwrap_err();
    let messages: Vec<_> = order.diagnostics.iter().map(ToString::to_string).collect();
    assert_eq!(
        messages,
        ["ent1.vhd: error: found circular dependency: ent1.vhd -> ent2.vhd -> ent1.vhd"]
    );
}

#[test]
fn order_of_adding_libraries_is_kept() {
    for order in [[0, 1, 2, 3], [3, 1, 0, 2], [2, 3, 1, 0]] {
        let mut test = TestProject::new();
        for index in order {
            test.add_library(&format!("lib{index}"));
        }
        let names: Vec<String> = test
            .project
            .libraries()
            .map(|(_, library)| library.name.clone())
            .collect();
        let expected: Vec<String> = order.iter().map(|index| format!("lib{index}")).collect();
        assert_eq!(names, expected);
    }
}

const BUFFERS: &str = "\
library ieee;
use ieee.std_logic_1164.all;

entity buffer1 is
  port (Q : out std_logic);
end entity;

architecture arch of buffer1 is begin
  Q <= '1';
end architecture;

library ieee;
use ieee.std_logic_1164.all;

entity buffer2 is
  port (Q : out std_logic);
end entity;

architecture arch of buffer2 is
  component buffer1
    port (Q : out std_logic);
  end component buffer1;

begin
  my_buffer_i : buffer1
    port map (Q => Q);
end architecture;
";

#[test]
fn circular_dependencies_through_libraries() {
    let mut test = TestProject::new();
    test.add_library("lib_1");
    test.add_library("lib_2");
    test.add_library("lib");
    test.add("lib_1", "file1.vhd", BUFFERS);
    test.add("lib_2", "file2.vhd", BUFFERS);
    let file3 = test.add(
        "lib",
        "file3.vhd",
        "\
library lib_1;

entity your_buffer is
end entity;

architecture arch of your_buffer is
begin
  my_buffer_i : entity lib_1.buffer1;
end architecture;
",
    );
    assert_eq!(test.compile_order_of(&[file3]).len(), 2);
}

#[test]
fn dependencies_on_multiple_libraries() {
    let mut test = TestProject::new();
    test.add_library("lib_1");
    test.add_library("lib_2");
    test.add_library("lib");
    test.add("lib_1", "file1.vhd", BUFFERS);
    let lib2_file1 = test.add("lib_2", "lib2/file1.vhd", BUFFERS);
    let file3 = test.add(
        "lib",
        "file3.vhd",
        "\
library ieee;use ieee.std_logic_1164.all;
library lib_1;entity your_buffer is port (D : in std_logic; Q : out std_logic);end entity;
architecture arch of your_buffer is
component buffer1 port (D : in  std_logic;Q : out std_logic);end component buffer1;
begin  my_buffer_i : buffer1 port map (D => D,Q => Q);end architecture;
",
    );
    assert!(!test.compile_order_of(&[file3]).contains(&lib2_file1));
}

#[test]
fn dependencies_on_separated_architecture() {
    let mut test = TestProject::new();
    test.add_library("lib");
    test.add(
        "lib",
        "file1.vhd",
        "\
library ieee;
use ieee.std_logic_1164.all;

entity buffer1 is
  port (D : in std_logic;
        Q : out std_logic);
end entity;
",
    );
    let file1_arch = test.add(
        "lib",
        "file1_arch.vhd",
        "\
library ieee;
use ieee.std_logic_1164.all;

architecture arch of buffer1 is
begin
  Q <= D;
end architecture;
",
    );
    let file3 = test.add(
        "lib",
        "file3.vhd",
        "\
library ieee;
use ieee.std_logic_1164.all;

entity your_buffer is
port (D : in std_logic; Q : out std_logic);
end entity;

architecture arch of your_buffer is
begin
my_buffer_i : entity work.buffer1
  port map (D => D,Q => Q);
end architecture;
",
    );
    assert!(test.compile_order_of(&[file3]).contains(&file1_arch));
}

#[test]
fn external_library_units_are_not_required() {
    let mut test = TestProject::new();
    test.project
        .add_library("ext", VhdlStandard::Vhdl2008, Some("/ext".into()))
        .unwrap();
    test.add_library("lib");
    let user = test.add(
        "lib",
        "user.vhd",
        "library ext;\nuse ext.pkg.all;\nentity user is end;",
    );
    assert!(test.library("ext").is_external());
    assert_eq!(test.compile_order_of(&[user]), [user]);
}

#[test]
fn file_standard_defaults_to_library_standard() {
    let mut test = TestProject::new();
    let library = test
        .project
        .add_library("lib", VhdlStandard::Vhdl1993, None)
        .unwrap();
    let default = test.add("lib", "a.vhd", "");
    let explicit = test.project.add_source_file(
        library,
        Utf8Path::new("b.vhd"),
        Some(VhdlStandard::Vhdl2019),
        ContentHash::of(b""),
        None,
    );
    assert_eq!(
        test.project.file(default).vhdl_standard,
        VhdlStandard::Vhdl1993
    );
    assert_eq!(
        test.project.file(explicit).vhdl_standard,
        VhdlStandard::Vhdl2019
    );
}

const CELLS_PKG: &str = "\
library ieee;
use ieee.std_logic_1164.all;

package cells_pkg is
  component cell is
    port (q : out std_logic);
  end component;
end package;
";

const CELL_ENTITY: &str = "\
library ieee;
use ieee.std_logic_1164.all;

entity cell is
  port (q : out std_logic);
end entity;
";

const CELL_ARCHITECTURE: &str = "\
architecture rtl of cell is
begin
  q <= '1';
end architecture;
";

/// A project with the libraries `cells` and `top`.
///
/// `cells` contains the package `cells_pkg`, the entity `cell`, and its architecture, each in a
/// file of its own.
/// `top` is empty.
struct CellsProject {
    test: TestProject,
    cells_pkg: FileId,
    cell: FileId,
    cell_architecture: FileId,
}

impl CellsProject {
    fn new() -> Self {
        let mut test = TestProject::new();
        test.add_library("cells");
        test.add_library("top");
        let cells_pkg = test.add("cells", "cells_pkg.vhd", CELLS_PKG);
        let cell = test.add("cells", "cell.vhd", CELL_ENTITY);
        let cell_architecture = test.add("cells", "cell_rtl.vhd", CELL_ARCHITECTURE);
        Self {
            test,
            cells_pkg,
            cell,
            cell_architecture,
        }
    }

    /// Adds `top.vhd` to the library `top`.
    ///
    /// The file has the context clause `context`, the entity `top`, and an architecture that
    /// instantiates `component`.
    fn add_top(&mut self, context: &str, component: &str) -> FileId {
        self.test
            .add("top", "top.vhd", &top_code(context, component))
    }

    /// Adds another entity `cell` and its architecture to `library`, and returns their files.
    fn add_other_cell(&mut self, library: &str) -> [FileId; 2] {
        [
            self.test.add(library, "other_cell.vhd", CELL_ENTITY),
            self.test
                .add(library, "other_cell_rtl.vhd", CELL_ARCHITECTURE),
        ]
    }

    /// Whether the compile set of `target` contains all of `files`.
    fn includes_all(&self, target: FileId, files: &[FileId]) -> bool {
        let order = self.test.compile_order_of(&[target]);
        files.iter().all(|file| order.contains(file))
    }

    /// Whether the compile set of `target` contains `cells.cell` and its architecture.
    ///
    /// Panics if it contains only one of them.
    fn includes_cell(&self, target: FileId) -> bool {
        let order = self.test.compile_order_of(&[target]);
        let cell = order.contains(&self.cell);
        assert_eq!(cell, order.contains(&self.cell_architecture));
        cell
    }
}

fn top_code(context: &str, component: &str) -> String {
    format!(
        "\
library ieee;
use ieee.std_logic_1164.all;
{context}
entity top is
end entity;

architecture arch of top is
  signal q : std_logic;
begin
  u : {component} port map (q => q);
end architecture;
"
    )
}

#[test]
fn component_is_found_through_used_package() {
    let mut cells = CellsProject::new();
    let top = cells.add_top("library cells;\nuse cells.cells_pkg.all;", "cell");
    assert!(cells.includes_cell(top));
}

#[test]
fn component_is_found_through_used_library() {
    let mut cells = CellsProject::new();
    let top = cells.add_top("library cells;\nuse cells.all;", "cell");
    assert!(cells.includes_cell(top));
}

#[test]
fn component_is_found_through_context_reference() {
    let mut cells = CellsProject::new();
    cells.test.add_library("ctxs");
    cells.test.add(
        "ctxs",
        "cells_ctx.vhd",
        "context cells_ctx is\n  library cells;\n  use cells.cells_pkg.all;\nend context;\n",
    );
    let top = cells.add_top("library ctxs;\ncontext ctxs.cells_ctx;", "cell");
    assert!(cells.includes_cell(top));
}

#[test]
fn component_is_found_through_nested_context_reference() {
    let mut cells = CellsProject::new();
    cells.test.add_library("ctxs");
    cells.test.add(
        "ctxs",
        "cells_ctx.vhd",
        "context cells_ctx is\n  library cells;\n  use cells.cells_pkg.all;\nend context;\n",
    );
    cells.test.add(
        "ctxs",
        "outer_ctx.vhd",
        // A context declaration can't refer to `work` (LRM 13.3).
        "context outer_ctx is\n  library ctxs;\n  context ctxs.cells_ctx;\nend context;\n",
    );
    let top = cells.add_top("library ctxs;\ncontext ctxs.outer_ctx;", "cell");
    assert!(cells.includes_cell(top));
}

#[test]
fn component_is_found_through_context_of_primary_unit() {
    let mut cells = CellsProject::new();
    cells.test.add(
        "top",
        "top_entity.vhd",
        "library cells;\nuse cells.cells_pkg.all;\n\nentity top is\nend entity;\n",
    );
    let architecture = cells.test.add(
        "top",
        "top_arch.vhd",
        "\
architecture arch of top is
begin
  u : cell port map (q => open);
end architecture;
",
    );
    assert!(cells.includes_cell(architecture));
}

#[test]
fn component_with_library_and_package_prefix_is_found() {
    let mut cells = CellsProject::new();
    let top = cells.add_top("library cells;", "cells.cells_pkg.cell");
    assert!(cells.includes_cell(top));
    // The prefix is also a reference to the package.
    cells.test.assert_compiles(cells.cells_pkg, top);
}

#[test]
fn component_with_library_and_package_prefix_also_matches_visible_entity() {
    let mut cells = CellsProject::new();
    cells.test.add_library("other");
    let other_cell = cells.add_other_cell("other");
    let top = cells.add_top(
        "library cells, other;\nuse other.all;",
        "cells.cells_pkg.cell",
    );
    assert!(cells.includes_cell(top));
    // `use other.all` makes `other.cell` directly visible, so the default binding prefers it.
    assert!(cells.includes_all(top, &other_cell));
}

#[test]
fn component_with_work_prefix_is_found_in_own_library() {
    let mut cells = CellsProject::new();
    cells.test.add("top", "own_pkg.vhd", CELLS_PKG);
    let own_cell = cells.add_other_cell("top");
    let top = cells.add_top("library cells;", "work.cells_pkg.cell");
    assert!(cells.includes_all(top, &own_cell));
    // A library clause alone doesn't make `cells` visible.
    assert!(!cells.includes_cell(top));
}

#[test]
fn component_with_package_prefix_matches_entities_in_own_and_used_library() {
    let mut cells = CellsProject::new();
    let own_cell = cells.add_other_cell("top");
    let top = cells.add_top("library cells;\nuse cells.cells_pkg.all;", "cells_pkg.cell");
    assert!(cells.includes_cell(top));
    assert!(cells.includes_all(top, &own_cell));
}

#[test]
fn component_does_not_match_package() {
    let mut cells = CellsProject::new();
    cells.test.add_library("pkgs");
    let package = cells
        .test
        .add("pkgs", "cell_pkg.vhd", "package cell is\nend package;\n");
    let top = cells.add_top("library pkgs;\nuse pkgs.all;", "cell");
    assert!(!cells.test.compile_order_of(&[top]).contains(&package));
}

#[test]
fn component_is_not_found_through_context_of_used_package() {
    let mut cells = CellsProject::new();
    cells.test.add(
        "top",
        "p.vhd",
        "library cells;\nuse cells.cells_pkg.all;\n\npackage p is\nend package;\n",
    );
    let top = cells.add_top("use work.p.all;", "cell");
    assert!(!cells.includes_cell(top));
}

#[test]
fn component_matches_entities_in_own_and_used_library() {
    let mut cells = CellsProject::new();
    let own_cell = cells.add_other_cell("top");
    let top = cells.add_top("library cells;\nuse cells.cells_pkg.all;", "cell");
    assert!(cells.includes_cell(top));
    assert!(cells.includes_all(top, &own_cell));
}

// -------------------------------------------------------------------------------------------------
// SystemVerilog
// -------------------------------------------------------------------------------------------------

#[test]
fn sv_names_are_case_sensitive() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let upper = test.add_sv(
        "lib",
        "upper.sv",
        "module Top;\nendmodule\npackage Pkg;\nendpackage\n",
    );
    let lower = test.add_sv(
        "lib",
        "lower.sv",
        "module top;\nendmodule\npackage pkg;\nendpackage\n",
    );
    test.project.finish();
    let library = test.library("lib");
    assert_eq!(
        library.sv_definition("Top"),
        Some((SvDefinitionKind::Module, upper))
    );
    assert_eq!(
        library.sv_definition("top"),
        Some((SvDefinitionKind::Module, lower))
    );
    assert_eq!(library.sv_package("Pkg"), Some(upper));
    assert_eq!(library.sv_package("pkg"), Some(lower));
    assert_eq!(library.sv_definition("TOP"), None);
    assert_eq!(test.project.diagnostics(), []);
    assert_eq!(test.project.file(upper).kind, FileKind::SystemVerilog);
    assert!(test.project.file(upper).design_units.is_empty());
}

#[test]
fn entity_and_module_of_the_same_name_coexist() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let entity = test.add("lib", "e.vhd", "entity counter is end;");
    let module = test.add_sv("lib", "m.sv", "module counter;\nendmodule\n");
    test.project.finish();
    let library = test.library("lib");
    assert_eq!(library.primary_unit("counter").unwrap().file, entity);
    assert_eq!(
        library.sv_definition("counter"),
        Some((SvDefinitionKind::Module, module))
    );
    assert_eq!(test.project.diagnostics(), []);
}

#[test]
fn duplicate_sv_definitions_and_packages_are_reported() {
    let mut test = TestProject::new();
    test.add_library("lib");
    test.add_sv(
        "lib",
        "a.sv",
        "module m;\nendmodule\npackage p;\nendpackage\n",
    );
    let second = test.add_sv(
        "lib",
        "b.sv",
        "interface m;\nendinterface\npackage p;\nendpackage\n",
    );
    // A package and a module of the same name are in different name spaces.
    test.add_sv("lib", "c.sv", "module p;\nendmodule\n");
    test.project.finish();
    let range = |line, start, end| Range {
        start: Position::new(line, start),
        end: Position::new(line, end),
    };
    assert_eq!(
        test.project.diagnostics(),
        [
            Diagnostic::warning("interface 'm' previously defined in a.sv")
                .in_file("b.sv")
                .at(Some(range(1, 11, 11))),
            Diagnostic::warning("package 'p' previously defined in a.sv")
                .in_file("b.sv")
                .at(Some(range(3, 9, 9))),
        ]
    );
    // The later definition wins, as in VHDL.
    assert_eq!(
        test.library("lib").sv_definition("m"),
        Some((SvDefinitionKind::Interface, second))
    );
}

#[test]
fn import_in_another_library_is_an_analysis_dependency() {
    let mut test = TestProject::new();
    test.add_library("pkgs");
    test.add_library("rtl");
    let pkg = test.add_sv("pkgs", "types_pkg.sv", "package types_pkg;\nendpackage\n");
    let other = test.add_sv("pkgs", "other_pkg.sv", "package other_pkg;\nendpackage\n");
    let import = test.add_sv(
        "rtl",
        "a.sv",
        "module a;\n  import types_pkg::*;\nendmodule\n",
    );
    let reference = test.add_sv("rtl", "b.sv", "module b;\n  other_pkg::t x;\nendmodule\n");
    test.project.finish();
    test.assert_compiles(pkg, import);
    test.assert_compiles(other, reference);
    test.assert_not_compiles(pkg, reference);
    assert_eq!(test.sv_dependencies("rtl"), ["pkgs"]);
    assert_eq!(test.sv_dependencies("pkgs"), [] as [&str; 0]);
}

#[test]
fn interface_port_is_an_analysis_dependency() {
    let mut test = TestProject::new();
    test.add_library("ifs");
    test.add_library("rtl");
    let interface = test.add_sv("ifs", "bus_if.sv", "interface bus_if;\nendinterface\n");
    let module = test.add_sv("ifs", "sub.sv", "module sub;\nendmodule\n");
    let user = test.add_sv(
        "rtl",
        "user.sv",
        "module user(bus_if.master bus, bus_if other);\n  sub u_sub();\nendmodule\n",
    );
    test.project.finish();
    test.assert_compiles(interface, user);
    // An instance of a module is only an implementation dependency.
    test.assert_not_compiles(module, user);
    assert!(test.depends_on(user, module, true));
    // Only the interface adds a library.
    assert_eq!(test.sv_dependencies("rtl"), ["ifs"]);
}

#[test]
fn instances_and_components_are_implementation_dependencies_across_languages() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let entity = test.add("lib", "leaf.vhd", "entity Leaf is end;");
    let architecture = test.add("lib", "leaf_a.vhd", "architecture a of leaf is begin end;");
    let module = test.add_sv("lib", "counter.sv", "module Counter;\nendmodule\n");
    let sv_top = test.add_sv(
        "lib",
        "sv_top.sv",
        "module sv_top;\n  LEAF u_leaf();\nendmodule\n",
    );
    let vhdl_top = test.add(
        "lib",
        "vhdl_top.vhd",
        "entity vhdl_top is end;\narchitecture a of vhdl_top is\n  component counter is end \
         component;\nbegin\n  u_counter : counter port map (q => q);\nend;",
    );
    test.project.finish();
    // From SystemVerilog to VHDL, where the case doesn't matter.
    assert!(test.depends_on(sv_top, entity, true));
    assert!(test.depends_on(sv_top, architecture, true));
    assert!(!test.depends_on(sv_top, entity, false));
    // From VHDL to SystemVerilog.
    assert!(test.depends_on(vhdl_top, module, true));
    assert!(!test.depends_on(vhdl_top, module, false));
}

#[test]
fn derived_sv_dependencies_in_first_use_order_with_vunit_lib_last() {
    let mut test = TestProject::new();
    test.add_library("vunit_lib");
    test.add_library("a");
    test.add_library("b");
    test.add_library("c");
    test.add_library("vhdl");
    test.add_sv(
        "vunit_lib",
        "vunit_pkg.sv",
        "package vunit_pkg;\nendpackage\n",
    );
    test.add_sv("a", "pa.sv", "package pa;\nendpackage\n");
    test.add_sv("b", "ib.sv", "interface ib;\nendinterface\n");
    test.add_sv("c", "pc.sv", "package pc;\nendpackage\n");
    test.add_sv(
        "c",
        "top.sv",
        "module top(ib port);\n  import pa::*;\n  pc::t x;\n  import pa::y;\nendmodule\n",
    );
    test.add("vhdl", "e.vhd", "entity e is end;");
    test.project.finish();
    // The interface port comes after the imports and references of the same file.
    assert_eq!(test.sv_dependencies("c"), ["a", "b", "vunit_lib"]);
    assert_eq!(test.sv_dependencies("a"), ["vunit_lib"]);
    assert_eq!(test.sv_dependencies("vunit_lib"), [] as [&str; 0]);
    assert_eq!(test.sv_dependencies("vhdl"), [] as [&str; 0]);
}

#[test]
fn an_import_of_vunit_pkg_keeps_vunit_lib_last_and_once() {
    let mut test = TestProject::new();
    test.add_library("vunit_lib");
    test.add_library("a");
    test.add_library("b");
    test.add_sv(
        "vunit_lib",
        "vunit_pkg.sv",
        "package vunit_pkg;\nendpackage\n",
    );
    test.add_sv("b", "pb.sv", "package pb;\nendpackage\n");
    test.add_sv(
        "a",
        "tb.sv",
        "module tb;\n  import vunit_pkg::*;\n  import pb::*;\nendmodule\n",
    );
    test.project.finish();
    // `vunit_lib` stays last, even if a file imports from it first.
    assert_eq!(test.sv_dependencies("a"), ["b", "vunit_lib"]);
}

#[test]
fn explicit_sv_libraries_replace_the_derived_ones() {
    let mut test = TestProject::new();
    test.add_library("vunit_lib");
    test.add_library("a");
    test.add_library("b");
    test.add_library("c");
    test.add_sv(
        "vunit_lib",
        "vunit_pkg.sv",
        "package vunit_pkg;\nendpackage\n",
    );
    test.add_sv("b", "pb.sv", "package pb;\nendpackage\n");
    test.add_sv("a", "a.sv", "module a;\n  import pb::*;\nendmodule\n");
    test.add_sv("c", "c.sv", "module c;\n  import pb::*;\nendmodule\n");
    test.set_sv_libraries("a", &["C"]);
    test.set_sv_libraries("c", &["vunit_lib", "b"]);
    test.project.finish();
    assert_eq!(test.sv_dependencies("a"), ["c", "vunit_lib"]);
    // The option names `vunit_lib` itself, so it isn't added a second time.
    assert_eq!(test.sv_dependencies("c"), ["vunit_lib", "b"]);
    assert_eq!(test.project.diagnostics(), []);
    let library_a = test.project.find_library("a").unwrap();
    assert_eq!(
        test.project.analyze_args(library_a),
        ["--sv-library=c", "--sv-library=vunit_lib"]
    );
}

#[test]
fn a_cycle_of_derived_sv_dependencies_is_an_error() {
    let mut test = TestProject::new();
    test.add_library("a");
    test.add_library("b");
    test.add_sv(
        "a",
        "a.sv",
        "package pa;\nendpackage\nmodule ma;\n  import pb::*;\nendmodule\n",
    );
    test.add_sv(
        "b",
        "b.sv",
        "package pb;\nendpackage\nmodule mb;\n  import pa::*;\nendmodule\n",
    );
    test.project.finish();
    let errors = test.project.sv_library_cycle_errors();
    assert_eq!(
        errors,
        [Diagnostic::error(
            "SystemVerilog libraries depend on each other in a cycle, which can't be compiled: \
             a -> b -> a; library 'a' depends on 'b': a.sv imports package 'pb' of 'b'; library \
             'b' depends on 'a': b.sv imports package 'pa' of 'a'; an explicit 'sv-libraries' \
             list in [libraries.NAME.options] breaks the cycle"
        )
        .in_file("a.sv")]
    );
    assert_eq!(test.project.diagnostics(), errors);
}

#[test]
fn an_explicit_list_breaks_a_cycle() {
    let mut test = TestProject::new();
    test.add_library("a");
    test.add_library("b");
    test.add_sv(
        "a",
        "a.sv",
        "package pa;\nendpackage\nmodule ma;\n  import pb::*;\nendmodule\n",
    );
    test.add_sv(
        "b",
        "b.sv",
        "package pb;\nendpackage\nmodule mb;\n  import pa::*;\nendmodule\n",
    );
    test.set_sv_libraries("b", &[]);
    test.project.finish();
    assert_eq!(test.project.diagnostics(), []);
}

#[test]
fn a_cycle_through_an_explicit_list_is_an_error() {
    let mut test = TestProject::new();
    test.add_library("a");
    test.add_library("b");
    test.add_sv("a", "a.sv", "package pa;\nendpackage\n");
    test.add_sv("b", "b.sv", "module mb;\n  pa::t x;\nendmodule\n");
    test.set_sv_libraries("a", &["b"]);
    test.project.finish();
    assert_eq!(
        test.project.sv_library_cycle_errors(),
        [Diagnostic::error(
            "SystemVerilog libraries depend on each other in a cycle, which can't be compiled: \
             a -> b -> a; library 'a' depends on 'b': its 'sv-libraries' list names 'b'; library \
             'b' depends on 'a': b.sv refers to package 'pa' of 'a'; an explicit 'sv-libraries' \
             list in [libraries.NAME.options] breaks the cycle"
        )
        .in_file("b.sv")]
    );
}

#[test]
fn an_instance_of_a_definition_of_one_other_library_adds_it_in_first_use_order() {
    let mut test = TestProject::new();
    test.add_library("vunit_lib");
    test.add_library("pkgs");
    test.add_library("ip");
    test.add_library("ifs");
    test.add_library("rtl");
    test.add_sv(
        "vunit_lib",
        "vunit_pkg.sv",
        "package vunit_pkg;\nendpackage\n",
    );
    test.add_sv("pkgs", "p.sv", "package p;\nendpackage\n");
    let leaf = test.add_sv("ip", "leaf.sv", "module leaf;\nendmodule\n");
    test.add_sv("ifs", "bus_if.sv", "interface bus_if;\nendinterface\n");
    let counter = test.add_sv(
        "rtl",
        "counter.sv",
        "module counter(bus_if port);\n  leaf u_leaf();\n  import p::*;\nendmodule\n",
    );
    test.project.finish();
    // The order is that of the first use. In a file, the imports come before the interface ports
    // and the instances.
    assert_eq!(
        test.sv_dependencies("rtl"),
        ["pkgs", "ifs", "ip", "vunit_lib"]
    );
    assert!(test.depends_on(counter, leaf, true));
    assert!(!test.depends_on(counter, leaf, false));
    assert_eq!(test.project.diagnostics(), []);
}

#[test]
fn an_instance_of_an_entity_of_one_other_library_adds_it() {
    let mut test = TestProject::new();
    test.add_library("vhdl");
    test.add_library("rtl");
    let entity = test.add("vhdl", "leaf.vhd", "entity Leaf is end;");
    let architecture = test.add("vhdl", "leaf_a.vhd", "architecture a of leaf is begin end;");
    let top = test.add_sv(
        "rtl",
        "top.sv",
        "module top;\n  LEAF u_leaf();\nendmodule\n",
    );
    test.project.finish();
    assert_eq!(test.sv_dependencies("rtl"), ["vhdl"]);
    assert!(test.depends_on(top, entity, true));
    assert!(test.depends_on(top, architecture, true));
    // A library without SystemVerilog files has no SystemVerilog dependencies.
    assert_eq!(test.sv_dependencies("vhdl"), [] as [&str; 0]);
}

/// An instance finds a VHDL configuration in the same way as an entity.
///
/// The configuration depends on its entity and the entity's architectures.
#[test]
fn an_instance_of_a_configuration_of_one_other_library_adds_it() {
    let mut test = TestProject::new();
    test.add_library("vhdl");
    test.add_library("rtl");
    let entity = test.add("vhdl", "leaf.vhd", "entity Leaf is end;");
    let architecture = test.add("vhdl", "leaf_a.vhd", "architecture a of leaf is begin end;");
    let configuration = test.add(
        "vhdl",
        "leaf_cfg.vhd",
        "configuration Leaf_Cfg of leaf is for a end for; end;",
    );
    let local = test.add(
        "rtl",
        "own.vhd",
        "entity own is end;\narchitecture a of own is begin end;\nconfiguration own_cfg of own is \
         for a end for; end;",
    );
    let top = test.add_sv(
        "rtl",
        "top.sv",
        "module top;\n  LEAF_CFG u_leaf();\n  own_cfg u_own();\nendmodule\n",
    );
    test.project.finish();
    assert_eq!(test.sv_dependencies("rtl"), ["vhdl"]);
    assert!(test.depends_on(top, configuration, true));
    assert!(!test.depends_on(top, configuration, false));
    assert!(test.depends_on(configuration, entity, true));
    assert!(test.depends_on(configuration, architecture, true));
    assert!(test.depends_on(top, local, true));
}

/// A definition or an entity takes precedence over configurations of the same name in other
/// libraries.
///
/// The configurations therefore don't make the name ambiguous.
/// Two configurations with the same name are ambiguous, however.
#[test]
fn a_configuration_yields_to_a_definition_or_an_entity_of_its_name() {
    let mut test = TestProject::new();
    for library in ["cfgs", "more_cfgs", "ents", "ip", "own_ip", "rtl"] {
        test.add_library(library);
    }
    let unused = test.add(
        "cfgs",
        "cfgs.vhd",
        "configuration leaf of e is for a end for; end;\n\
         configuration sub of e is for a end for; end;\n\
         configuration twice of e is for a end for; end;",
    );
    test.add(
        "more_cfgs",
        "more.vhd",
        "configuration twice of e is for a end for; end;",
    );
    test.add(
        "rtl",
        "own.vhd",
        "configuration core of e is for a end for; end;",
    );
    let entity = test.add("ents", "sub.vhd", "entity Sub is end;");
    let module = test.add_sv("ip", "leaf.sv", "module leaf;\nendmodule\n");
    let core = test.add_sv("own_ip", "core.sv", "module core;\nendmodule\n");
    let top = test.add_sv(
        "rtl",
        "top.sv",
        "module top;\n  leaf u_leaf();\n  sub u_sub();\n  twice u_twice();\n  core \
         u_core();\nendmodule\n",
    );
    test.project.finish();
    assert_eq!(test.sv_dependencies("rtl"), ["ip", "ents", "own_ip"]);
    for bound in [module, entity, core] {
        assert!(test.depends_on(top, bound, true));
    }
    assert!(!test.depends_on(top, unused, true));
}

#[test]
fn an_instance_of_a_name_of_two_other_libraries_adds_neither() {
    let mut test = TestProject::new();
    test.add_library("a");
    test.add_library("b");
    test.add_library("c");
    test.add_library("rtl");
    test.add_library("ip");
    let in_a = test.add_sv("a", "leaf.sv", "module leaf;\nendmodule\n");
    let in_b = test.add("b", "leaf.vhd", "entity LEAF is end;");
    test.add_sv("c", "sub.sv", "module sub;\nendmodule\n");
    let sub = test.add_sv("ip", "sub.sv", "program sub;\nendprogram\n");
    let top = test.add_sv(
        "rtl",
        "top.sv",
        "module top;\n  leaf u_leaf();\n  sub u_sub();\nendmodule\n",
    );
    test.project.finish();
    assert_eq!(test.sv_dependencies("rtl"), [] as [&str; 0]);
    // No library was derived, so the binding doesn't find the instantiated units. They must not be
    // dependencies either.
    assert!(!test.depends_on(top, in_a, true));
    assert!(!test.depends_on(top, in_b, true));
    assert!(!test.depends_on(top, sub, true));
}

#[test]
fn an_instance_of_a_name_of_the_own_library_adds_nothing() {
    let mut test = TestProject::new();
    test.add_library("ip");
    test.add_library("rtl");
    let other_module = test.add_sv(
        "ip",
        "ip.sv",
        "module leaf;\nendmodule\nmodule sub;\nendmodule\n",
    );
    let own_module = test.add_sv("rtl", "leaf.sv", "module leaf;\nendmodule\n");
    let own_entity = test.add("rtl", "sub.vhd", "entity Sub is end;");
    let top = test.add_sv(
        "rtl",
        "top.sv",
        "module top;\n  leaf u_leaf();\n  sub u_sub();\nendmodule\n",
    );
    test.project.finish();
    assert_eq!(test.sv_dependencies("rtl"), [] as [&str; 0]);
    assert!(test.depends_on(top, own_module, true));
    assert!(test.depends_on(top, own_entity, true));
    assert!(!test.depends_on(top, other_module, true));
}

#[test]
fn an_instance_of_an_interface_name_adds_only_the_interface_library() {
    let mut test = TestProject::new();
    test.add_library("ifs");
    test.add_library("ip");
    test.add_library("rtl");
    test.add_sv("ifs", "bus_if.sv", "interface bus_if;\nendinterface\n");
    test.add_sv("ip", "bus_if.sv", "module bus_if;\nendmodule\n");
    test.add_sv(
        "rtl",
        "top.sv",
        "module top;\n  bus_if u_bus();\nendmodule\n",
    );
    test.project.finish();
    assert_eq!(test.sv_dependencies("rtl"), ["ifs"]);
}

#[test]
fn an_instance_adds_no_library_that_names_the_own_one_in_a_library_clause() {
    let mut test = TestProject::new();
    test.add_library("vhdl");
    test.add_library("rtl");
    test.add("vhdl", "leaf.vhd", "entity leaf is end;");
    test.add(
        "vhdl",
        "wrap.vhd",
        "library rtl;\nuse rtl.all;\nentity wrap is end;\narchitecture a of wrap is\n  \
         component counter is end component;\nbegin\n  u : component counter;\nend;",
    );
    test.add_sv(
        "rtl",
        "counter.sv",
        "module counter;\n  leaf u_leaf();\nendmodule\n",
    );
    test.project.finish();
    // If `rtl` searched `vhdl`, the library clause would complete a cycle, and the libraries
    // couldn't be loaded.
    assert_eq!(test.sv_dependencies("rtl"), [] as [&str; 0]);
    assert_eq!(test.project.diagnostics(), []);
}

#[test]
fn a_cycle_of_an_instance_and_an_import_is_an_error() {
    let mut test = TestProject::new();
    test.add_library("a");
    test.add_library("b");
    test.add_sv("a", "a.sv", "module ma;\n  mb u_mb();\nendmodule\n");
    test.add_sv(
        "b",
        "b.sv",
        "package pb;\nendpackage\nmodule mb;\n  import pa::*;\nendmodule\n",
    );
    test.add_sv("a", "pa.sv", "package pa;\nendpackage\n");
    test.project.finish();
    assert_eq!(
        test.project.sv_library_cycle_errors(),
        [Diagnostic::error(
            "SystemVerilog libraries depend on each other in a cycle, which can't be compiled: \
             a -> b -> a; library 'a' depends on 'b': a.sv instantiates 'mb' of 'b'; library 'b' \
             depends on 'a': b.sv imports package 'pa' of 'a'; an explicit 'sv-libraries' list \
             in [libraries.NAME.options] breaks the cycle"
        )
        .in_file("a.sv")]
    );
}

#[test]
fn analyze_args_of_a_library_without_sv_files_have_no_sv_keys() {
    use std::collections::BTreeMap;

    use crate::spec::Define;
    use crate::spec::IncludeDir;

    let mut test = TestProject::new();
    test.add_library("vunit_lib");
    test.add_library("vhdl");
    test.add_library("rtl");
    test.add_sv(
        "vunit_lib",
        "vunit_pkg.sv",
        "package vunit_pkg;\nendpackage\n",
    );
    test.add("vhdl", "e.vhd", "entity e is end;");
    test.add_sv("rtl", "m.sv", "module m;\nendmodule\n");
    let options = Options {
        relaxed: true,
        include_dirs: Some(vec![IncludeDir::new("/inc")]),
        defines: BTreeMap::from([("W".to_owned(), Define::text("8"))]),
        ..Options::default()
    };
    for name in ["vhdl", "rtl"] {
        let id = test.project.find_library(name).unwrap();
        test.project.set_library_options(id, options.clone());
    }
    test.project.finish();
    let args = |name: &str| {
        test.project
            .analyze_args(test.project.find_library(name).unwrap())
    };
    assert_eq!(args("vhdl"), ["--relaxed"]);
    assert_eq!(
        args("rtl"),
        [
            "--relaxed",
            "--include-dir=/inc",
            "--define=W=8",
            "--sv-library=vunit_lib"
        ]
    );
    assert_eq!(args("vunit_lib"), [] as [&str; 0]);
}

/// An entity aspect can name a module, which is then an analysis dependency
/// (`doc/mixed_language.md` MX3.6).
///
/// This requires that the library has no entity of the name.
/// The module with exactly this spelling is preferred over the only one that matches if case is
/// ignored.
/// An extended identifier matches only exactly.
#[test]
fn an_entity_aspect_of_a_module_is_an_analysis_dependency() {
    let mut test = TestProject::new();
    test.add_library("rtl");
    test.add_library("top");
    let exact = test.add_sv("rtl", "exact.sv", "module Counter;\nendmodule\n");
    let exact_lower = test.add_sv("rtl", "exact_lower.sv", "module counter;\nendmodule\n");
    let folded = test.add_sv("rtl", "folded.sv", "module FIFO;\nendmodule\n");
    let extended = test.add_sv("rtl", "extended.sv", "module Mixed;\nendmodule\n");
    let direct = test.add(
        "top",
        "direct.vhd",
        "library rtl;\nentity direct is end;\narchitecture a of direct is\nbegin\n  u1 : entity \
         rtl.Counter;\n  u2 : entity rtl.fifo port map (a => b);\n  u3 : entity rtl.\\Mixed\\;\n  \
         u4 : entity rtl.\\mixed\\;\nend;",
    );
    let binding = test.add(
        "top",
        "binding.vhd",
        "library rtl;\nentity binding is end;\narchitecture a of binding is\n  component c is end \
         component;\n  for u : c use entity rtl.counter;\nbegin\n  u : c port map (a => b);\nend;",
    );
    test.project.finish();
    test.assert_compiles(exact, direct);
    test.assert_not_compiles(exact_lower, direct);
    test.assert_compiles(folded, direct);
    test.assert_compiles(extended, direct);
    test.assert_compiles(exact_lower, binding);
    test.assert_not_compiles(exact, binding);
}

/// An entity takes precedence over a module of the same name (`doc/mixed_language.md` MX3.3 and
/// MX3.6).
///
/// If several modules match only in case, all of them are dependencies.
/// The analysis then reports that the name is ambiguous.
#[test]
fn an_entity_suppresses_the_module_and_ambiguous_modules_are_all_dependencies() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let entity = test.add("lib", "counter.vhd", "entity counter is end;");
    let module = test.add_sv("lib", "counter.sv", "module Counter;\nendmodule\n");
    let upper = test.add_sv("lib", "fifo_upper.sv", "module FIFO;\nendmodule\n");
    let mixed = test.add_sv("lib", "fifo_mixed.sv", "module Fifo;\nendmodule\n");
    let user = test.add(
        "lib",
        "user.vhd",
        "entity user is end;\narchitecture a of user is\nbegin\n  u1 : entity work.Counter;\n  \
         u2 : entity work.fifo;\nend;",
    );
    test.project.finish();
    test.assert_compiles(entity, user);
    test.assert_not_compiles(module, user);
    test.assert_compiles(upper, user);
    test.assert_compiles(mixed, user);
}

/// A use clause or a selected name can name a SystemVerilog package (`doc/mixed_language.md`
/// MX10.1).
///
/// This requires that the library has no VHDL design unit of the name.
/// A selected name that finds nothing is ignored.
#[test]
fn use_clauses_and_selected_names_of_sv_packages_are_analysis_dependencies() {
    let mut test = TestProject::new();
    test.add_library("pkgs");
    test.add_library("top");
    let types = test.add_sv("pkgs", "types.sv", "package Types_Pkg;\nendpackage\n");
    let config = test.add_sv("pkgs", "config.sv", "package config_pkg;\nendpackage\n");
    let vhdl = test.add("pkgs", "vhdl.vhd", "package util is end;");
    let shadowed = test.add_sv("pkgs", "util.sv", "package util;\nendpackage\n");
    let user = test.add(
        "top",
        "user.vhd",
        "library pkgs;\nuse pkgs.types_pkg.all;\nuse pkgs.util.all;\nentity user is\n  generic \
         (n : natural := pkgs.Config_Pkg.DEPTH + rec.field.x + pkgs.nothing.x);\nend;",
    );
    test.project.finish();
    test.assert_compiles(types, user);
    test.assert_compiles(config, user);
    test.assert_compiles(vhdl, user);
    test.assert_not_compiles(shadowed, user);
    // A selected name doesn't make its library visible to a component.
    let file = test.project.file(user);
    let references = test.project.context_references(user, file);
    assert_eq!(
        test.project
            .visible_libraries(file.library, &references)
            .len(),
        2
    );
}

/// An import can name a VHDL package if its spelling is exactly that of the package's declaration
/// (`doc/mixed_language.md` MX10.3).
///
/// The package is an analysis dependency, and its body is an implementation dependency.
/// A SystemVerilog package of the same name in any of the searched libraries takes precedence.
#[test]
fn an_import_of_a_vhdl_package_by_its_declared_spelling() {
    let mut test = TestProject::new();
    test.add_library("vhd");
    test.add_library("rtl");
    let package = test.add("vhd", "cfg.vhd", "package Cfg_Pkg is end;");
    let body = test.add("vhd", "cfg_body.vhd", "package body cfg_pkg is end;");
    let extended = test.add("vhd", "ext.vhd", "package \\Ext Pkg\\ is end;");
    let shadowed = test.add("vhd", "types.vhd", "package types is end;");
    let types = test.add_sv("rtl", "types.sv", "package types;\nendpackage\n");
    let user = test.add_sv(
        "rtl",
        "user.sv",
        "module user;\n  import Cfg_Pkg::*;\n  import types::*;\nendmodule\n",
    );
    let folded = test.add_sv(
        "rtl",
        "folded.sv",
        "module folded;\n  import cfg_pkg::*;\nendmodule\n",
    );
    test.project.finish();
    assert_eq!(test.sv_dependencies("rtl"), ["vhd"]);
    test.assert_compiles(package, user);
    test.assert_not_compiles(body, user);
    assert!(test.depends_on(user, body, true));
    test.assert_compiles(types, user);
    test.assert_not_compiles(shadowed, user);
    test.assert_not_compiles(package, folded);
    // SystemVerilog names an extended identifier without its backslashes.
    let library = test.library("vhd");
    let spelled = |name: &str| library.vhdl_package_by_spelling(name).map(|(_, file)| file);
    assert_eq!(spelled("Ext Pkg"), Some(extended));
    assert_eq!(spelled("ext pkg"), None);
    assert_eq!(spelled("Cfg_Pkg"), Some(package));
    assert_eq!(test.project.diagnostics(), []);
}

/// An import adds no library if the importing library has a VHDL package of the name itself.
#[test]
fn an_import_of_an_own_vhdl_package_adds_no_library() {
    let mut test = TestProject::new();
    test.add_library("other");
    test.add_library("rtl");
    test.add("other", "p_other.vhd", "package p is end;");
    let own = test.add("rtl", "p.vhd", "package p is end;");
    let user = test.add_sv(
        "rtl",
        "user.sv",
        "module user;\n  import p::*;\nendmodule\n",
    );
    test.project.finish();
    assert_eq!(test.sv_dependencies("rtl"), [] as [&str; 0]);
    test.assert_compiles(own, user);
}

/// A component matches modules by the spelling in its declaration (`doc/mixed_language.md` MX3.1
/// and MX3.2).
///
/// The search covers the libraries of `use L.all`, and then the library of the declaration.
/// A module with exactly this spelling in any of them wins.
/// Otherwise, the first library with modules that match in any case decides, and all these modules
/// are dependencies.
#[test]
fn components_match_modules_by_the_spelling_of_their_declaration() {
    let mut test = TestProject::new();
    test.add_library("ip");
    test.add_library("top");
    let ip_upper = test.add_sv("ip", "ip_upper.sv", "module COUNTER;\nendmodule\n");
    let own_exact = test.add_sv("top", "own_exact.sv", "module Counter;\nendmodule\n");
    let ip_fifo = test.add_sv("ip", "ip_fifo.sv", "module FIFO;\nendmodule\n");
    let own_fifo = test.add_sv("top", "own_fifo.sv", "module Fifo;\nendmodule\n");
    let own_leaf_a = test.add_sv("top", "leaf_a.sv", "module LEAF;\nendmodule\n");
    let own_leaf_b = test.add_sv("top", "leaf_b.sv", "module Leaf;\nendmodule\n");
    test.add(
        "top",
        "comps.vhd",
        "package comps is\n  component Counter is end component;\nend package;",
    );
    let user = test.add(
        "top",
        "user.vhd",
        "library ip;\nuse ip.all;\nuse work.comps.all;\nentity user is end;\narchitecture a \
         of user is\n  component fifo is end component;\n  component leaf is end \
         component;\nbegin\n  u1 : counter port map (a => b);\n  u2 : fifo port map (a => b);\n  \
         u3 : leaf port map (a => b);\nend;",
    );
    test.project.finish();
    // `Counter` matches exactly in the library of its declaration, although `ip` is searched first.
    assert!(test.depends_on(user, own_exact, true));
    assert!(!test.depends_on(user, ip_upper, true));
    // `fifo` matches only in case, so the module in `ip`, the first library, is taken.
    assert!(test.depends_on(user, ip_fifo, true));
    assert!(!test.depends_on(user, own_fifo, true));
    // `leaf` matches two modules in `top`, both only in case.
    assert!(test.depends_on(user, own_leaf_a, true));
    assert!(test.depends_on(user, own_leaf_b, true));
    assert!(!test.depends_on(user, own_exact, false));
}

/// A component that binds to an entity has no dependency on a module of the same name
/// (`doc/mixed_language.md` MX3.3).
#[test]
fn a_component_bound_to_an_entity_has_no_module_dependency() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let entity = test.add("lib", "counter.vhd", "entity counter is end;");
    let module = test.add_sv("lib", "counter.sv", "module counter;\nendmodule\n");
    let user = test.add(
        "lib",
        "user.vhd",
        "entity user is end;\narchitecture a of user is\n  component counter is end \
         component;\nbegin\n  u : counter port map (a => b);\nend;",
    );
    test.project.finish();
    assert!(test.depends_on(user, entity, true));
    assert!(!test.depends_on(user, module, true));
}

/// Two libraries form a cycle if a VHDL file names a SystemVerilog unit of the other library, and a
/// SystemVerilog file there imports a VHDL package of the first library.
///
/// The error describes both edges.
#[test]
fn a_cycle_through_a_view_is_an_error() {
    let mut test = TestProject::new();
    test.add_library("a");
    test.add_library("b");
    test.add("a", "cfg.vhd", "package cfg is end;");
    test.add(
        "a",
        "user.vhd",
        "library b;\nuse b.Types_Pkg.all;\nentity user is end;",
    );
    test.add_sv(
        "b",
        "types.sv",
        "package Types_Pkg;\nendpackage\nmodule m;\n  import cfg::*;\nendmodule\n",
    );
    test.project.finish();
    assert_eq!(test.sv_dependencies("b"), ["a"]);
    assert_eq!(
        test.project.sv_library_cycle_errors(),
        [Diagnostic::error(
            "Libraries depend on each other in a cycle, which can't be compiled: a -> b -> a; \
             library 'a' depends on 'b': user.vhd uses package 'Types_Pkg' of 'b'; \
             library 'b' depends on 'a': types.sv imports package 'cfg' of 'a'; an explicit \
             'sv-libraries' list in [libraries.NAME.options] breaks the cycle"
        )
        .in_file("user.vhd")]
    );
}

/// Two libraries form a cycle if their VHDL files name SystemVerilog packages of each other.
///
/// An `sv-libraries` list can't break this cycle, so the error doesn't suggest one.
#[test]
fn a_cycle_of_vhdl_references_suggests_no_list() {
    let mut test = TestProject::new();
    test.add_library("a");
    test.add_library("b");
    test.add_sv("a", "pa.sv", "package pa;\nendpackage\n");
    test.add_sv("b", "pb.sv", "package pb;\nendpackage\n");
    test.add(
        "a",
        "ua.vhd",
        "library b;\nuse b.pb.all;\nentity ua is end;",
    );
    test.add(
        "b",
        "ub.vhd",
        "library a;\nuse a.pa.all;\nentity ub is end;",
    );
    test.project.finish();
    assert_eq!(
        test.project.sv_library_cycle_errors(),
        [Diagnostic::error(
            "Libraries depend on each other in a cycle, which can't be compiled: a -> b -> a; \
             library 'a' depends on 'b': ua.vhd uses package 'pb' of 'b'; library 'b' depends on \
             'a': ub.vhd uses package 'pa' of 'a'"
        )
        .in_file("ua.vhd")]
    );
}

/// A selected name `lib.pkg.x` outside a use clause creates the same dependencies as a use clause
/// (LRM 13.5).
///
/// The package is an analysis dependency, and its body is an implementation dependency.
#[test]
fn a_selected_name_of_a_vhdl_package_is_a_dependency() {
    let mut test = TestProject::new();
    test.add_library("lib");
    let package = test.add(
        "lib",
        "p.vhd",
        "package p is\n  constant w : natural := 8;\nend;",
    );
    let body = test.add("lib", "p_body.vhd", "package body p is end;");
    let user = test.add(
        "lib",
        "user.vhd",
        "entity user is\n  generic (n : natural := work.p.w);\nend;",
    );
    test.project.finish();
    test.assert_compiles(package, user);
    test.assert_not_compiles(body, user);
    assert!(test.depends_on(user, body, true));
}

/// A project with a testbench `tb` that instantiates the entity `fifo`, and an entity `other` that
/// nothing needs.
///
/// Each entity is in a file of its own, together with its architecture.
/// Returns the project and the files of `tb` and `fifo`.
fn fifo_project() -> (TestProject, FileId, FileId) {
    let mut test = TestProject::new();
    test.add_library("lib");
    let fifo = test.add(
        "lib",
        "fifo.vhd",
        "entity fifo is\nend entity;\narchitecture rtl of fifo is\nbegin\nend architecture;\n",
    );
    test.add(
        "lib",
        "other.vhd",
        "entity other is\nend entity;\narchitecture rtl of other is\nbegin\nend architecture;\n",
    );
    let tb = test.add(
        "lib",
        "tb.vhd",
        "\
entity tb is
end entity;
architecture sim of tb is
begin
  dut : entity work.fifo;
end architecture;
",
    );
    (test, tb, fifo)
}

/// A verification unit is needed if it is bound to an entity in a needed file.
///
/// It is compiled after the entity.
/// A unit that is bound to another entity isn't needed.
#[test]
fn a_verification_unit_bound_to_a_needed_entity_is_needed() {
    let (mut test, tb, fifo) = fifo_project();
    let checks = test.add(
        "lib",
        "checks.vhd",
        "vunit fifo_checks (fifo) {\n  assert always true;\n}\n",
    );
    let path = test.add("lib", "path.vhd", "vunit tb_checks (tb.dut) {\n}\n");
    let other = test.add(
        "lib",
        "other_checks.vhd",
        "vunit other_checks (other) {\n}\n",
    );
    let order = test.compile_order_of(&[tb]);
    assert!(order.contains(&checks), "{order:?}");
    assert!(order.contains(&path), "{order:?}");
    assert!(!order.contains(&other), "{order:?}");
    assert!(
        !order
            .iter()
            .any(|&id| test.project.file(id).path == "other.vhd")
    );
    test.assert_compiles(fifo, checks);
    test.assert_compiles(tb, path);
    let unit = test.library("lib").primary_unit("fifo_checks").unwrap();
    assert_eq!(unit.kind, UnitKind::VerificationUnit);
    assert_eq!(unit.file, checks);
}

/// A verification unit that is bound to an architecture depends only on this architecture and its
/// entity.
///
/// A unit that is bound to an entity depends on all architectures of the entity, because its
/// analysis uses the one that was analyzed last.
/// All of them are therefore needed.
#[test]
fn a_binding_to_an_architecture_needs_that_architecture() {
    let mut test = entity_with_two_architectures();
    let file_of = |project: &TestProject, path: &str| {
        project.library("lib").file(Utf8Path::new(path)).unwrap()
    };
    let (ent, ent_a1, ent_a2) = (
        file_of(&test, "ent.vhd"),
        file_of(&test, "ent_a1.vhd"),
        file_of(&test, "ent_a2.vhd"),
    );
    let top = test.add(
        "lib",
        "top.vhd",
        "\
entity top is
end entity;
architecture a of top is
begin
  inst : entity work.ent(a1);
end architecture;
",
    );
    let a1_checks = test.add("lib", "a1_checks.vhd", "vunit a1_checks (ent(a1)) {\n}\n");
    let a2_checks = test.add("lib", "a2_checks.vhd", "vunit a2_checks (ent(a2)) {\n}\n");
    let without = test.compile_order_of(&[top]);
    assert!(without.contains(&a1_checks), "{without:?}");
    assert!(!without.contains(&a2_checks), "{without:?}");
    assert!(!without.contains(&ent_a2), "{without:?}");
    let ent_checks = test.add("lib", "ent_checks.vhd", "vunit ent_checks (ent) {\n}\n");
    let with = test.compile_order_of(&[top]);
    for needed in [ent_checks, ent_a2, a2_checks] {
        assert!(with.contains(&needed), "{with:?}");
    }
    test.assert_compiles(ent, a1_checks);
    test.assert_compiles(ent_a1, a1_checks);
    test.assert_not_compiles(ent_a2, a1_checks);
    test.assert_compiles(ent_a1, ent_checks);
    test.assert_compiles(ent_a2, ent_checks);
    // A binding to all architectures isn't an ambiguous instantiation.
    assert!(test.project.dependency_graph(false).diagnostics.is_empty());
}

/// The verification units that a needed unit inherits are needed, with their dependencies.
///
/// The default `vmode` of a library with a needed file is needed too, even if it is in a file of
/// its own.
#[test]
fn inherited_units_and_the_default_vmode_are_needed() {
    let (mut test, tb, _) = fifo_project();
    let pkg = test.add("lib", "pkg.vhd", "package pkg is\nend package;\n");
    let common = test.add(
        "lib",
        "common.vhd",
        "use work.pkg.all;\nvunit common {\n  assert always true;\n}\n",
    );
    let checks = test.add(
        "lib",
        "checks.vhd",
        "vunit fifo_checks (fifo) {\n  inherit common;\n}\n",
    );
    let default = test.add(
        "lib",
        "default.vhd",
        "vmode default {\n  default clock is true;\n}\n",
    );
    let order = test.compile_order_of(&[tb]);
    for file in [pkg, common, checks, default] {
        assert!(order.contains(&file), "{order:?}");
    }
    test.assert_compiles(common, checks);
    test.assert_compiles(pkg, common);
    test.assert_compiles(default, checks);
    test.assert_compiles(default, common);
}

/// The verification units that the `use vunit` of a needed configuration names are needed, and are
/// compiled before the configuration.
#[test]
fn units_that_a_configuration_uses_are_needed() {
    let (mut test, _, _) = fifo_project();
    let cfg_checks = test.add("lib", "cfg_checks.vhd", "vunit cfg_checks {\n}\n");
    let cfg = test.add(
        "lib",
        "cfg.vhd",
        "\
configuration cfg of tb is
  for sim
    for dut : fifo
      use vunit cfg_checks;
    end for;
  end for;
end configuration;
",
    );
    let default = test.add("lib", "default.vhd", "vmode default {\n}\n");
    let order = test.compile_order_of(&[cfg]);
    assert!(order.contains(&cfg_checks), "{order:?}");
    test.assert_compiles(cfg_checks, cfg);
    test.assert_compiles(default, cfg);
}

/// Without automatic binding, a verification unit that is bound to a needed entity isn't needed.
///
/// The default `vmode` is still needed.
#[test]
fn without_automatic_binding_header_bound_units_are_not_needed() {
    let (mut test, tb, _) = fifo_project();
    let checks = test.add("lib", "checks.vhd", "vunit fifo_checks (fifo) {\n}\n");
    let default = test.add("lib", "default.vhd", "vmode default {\n}\n");
    let graph = test.project.dependency_graph(true).graph;
    let needed = test.project.needed_files(&graph, [tb], false);
    assert!(!needed.contains(&checks), "{needed:?}");
    assert!(needed.contains(&default), "{needed:?}");
    assert!(
        test.project
            .needed_files(&graph, [tb], true)
            .contains(&checks)
    );
}

/// A verification unit can be bound to an entity in another library, which its library clause
/// names.
///
/// If the unit instantiates an entity, the verification units that are bound to this entity are
/// needed too.
#[test]
fn units_of_other_libraries_and_of_the_items_of_units_are_needed() {
    let (mut test, tb, fifo) = fifo_project();
    test.add_library("checks_lib");
    let monitor = test.add(
        "checks_lib",
        "monitor.vhd",
        "entity monitor is\nend entity;\narchitecture a of monitor is\nbegin\nend architecture;\n",
    );
    let checks = test.add(
        "checks_lib",
        "checks.vhd",
        "\
library lib;
vunit fifo_checks (lib.fifo(rtl)) {
  u_monitor : entity work.monitor;
}
",
    );
    let monitor_checks = test.add(
        "checks_lib",
        "monitor_checks.vhd",
        "vunit monitor_checks (monitor) {\n}\n",
    );
    let order = test.compile_order_of(&[tb]);
    for file in [checks, monitor, monitor_checks] {
        assert!(order.contains(&file), "{order:?}");
    }
    test.assert_compiles(fifo, checks);
    test.assert_compiles(monitor, checks);
}
