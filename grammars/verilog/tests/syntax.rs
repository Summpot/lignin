use lignin_base::{TextRange, TextSize};
use lignin_lang_verilog::{
    VerilogLanguage, ast, ast::SyntaxKind, ast::static_token_text as text, parse_verilog,
    parse_verilog_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, SyntaxNode, TextEdit};

fn valid(source: &str) -> ast::SourceFile {
    let tree = parse_verilog(source);
    assert_eq!(tree.live_root.text(text), source);
    assert!(
        tree.diagnostics.is_empty(),
        "{source}\n{:?}",
        tree.diagnostics
    );
    assert!(!tree.is_incomplete(), "{source}");
    ast::SourceFile::cast(SyntaxNode::new_root(tree.live_root)).unwrap()
}

fn nodes<T: AstNode>(root: &impl AstNode) -> Vec<T> {
    let mut stack = vec![root.syntax().clone()];
    let mut result = Vec::new();
    while let Some(node) = stack.pop() {
        stack.extend(node.children(text).into_iter().rev());
        if let Some(item) = T::cast(node) {
            result.push(item);
        }
    }
    result
}

const COUNTER: &str = r#"module counter #(
    parameter int WIDTH = 8, parameter logic [WIDTH-1:0] RESET = '0
) (
    input logic clk, rst_n, en,
    output logic [WIDTH-1:0] count
);
    always_ff @(posedge clk or negedge rst_n) begin : update
        if (!rst_n) count <= RESET;
        else if (en) count <= count + 1'b1;
    end : update
endmodule : counter
"#;

#[test]
fn ansi_header_and_clocked_process() {
    let root = valid(COUNTER);
    let ast::Item::ModuleDecl(module) = root.items().next().unwrap().unwrap() else {
        panic!("expected module")
    };
    assert_eq!(module.name().unwrap().text(text), "counter");
    let params = module
        .parameters()
        .unwrap()
        .items()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(params.len(), 2);
    assert_eq!(params[1].name().unwrap().text(text), "RESET");
    let ports = module
        .ports()
        .unwrap()
        .items()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(ports.len(), 4);
    let ast::PortEntry::Port(output) = &ports[3] else {
        panic!("expected output port")
    };
    assert!(matches!(
        output.direction(),
        Some(ast::Direction::KwOutput(_))
    ));
    assert_eq!(output.name().unwrap().text(text), "count");
    let body = module.body().unwrap();
    assert_eq!(body.end_label().unwrap().text(text), "counter");
    let ast::Item::AlwaysStmt(process) = body.items().next().unwrap().unwrap() else {
        panic!("expected always_ff")
    };
    assert_eq!(process.kind().unwrap().text(text), "always_ff");
    let events = nodes::<ast::EventTerm>(&process);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].edge().unwrap().text(text), "posedge");
    assert_eq!(events[1].edge().unwrap().text(text), "negedge");
    let assignments = nodes::<ast::Assignment>(&body);
    assert_eq!(assignments.len(), 2);
    assert_eq!(assignments[1].op().unwrap().text(text), "<=");
    assert!(matches!(assignments[1].rhs(), Ok(ast::Expr::AddExpr(_))));
}

#[test]
fn classic_ports_nets_gates_and_escaped_identifiers() {
    let root = valid(
        r#"// 1364 module
module mux(y, a, b, sel);
    output [7:0] y;
    input [7:0] a, b;
    input sel;
    wire signed [7:0] tmp;
    wire \foo[0] ;
    tri bus;
    supply0 gnd;
    supply1 vdd;
    and g0 (\foo[0] , sel, vdd);
    bufif1 (strong1, pull0) #2 g1 (bus, a[0], sel);
    assign #10 tmp = sel ? a : b, y = tmp;
endmodule
"#,
    );
    let ports = nodes::<ast::Port>(&root);
    assert_eq!(ports.len(), 4);
    assert!(ports.iter().all(|port| port.direction().is_none()));
    let decls = nodes::<ast::PortDecl>(&root);
    assert_eq!(decls.len(), 3);
    assert!(matches!(
        decls[0].direction(),
        Ok(ast::Direction::KwOutput(_))
    ));
    assert_eq!(nodes::<ast::GateInstantiation>(&root).len(), 2);
    assert!(
        nodes::<ast::Variable>(&root)
            .iter()
            .any(|v| v.name().unwrap().text(text) == r"\foo[0]")
    );
}

#[test]
fn combinational_latch_and_wildcard_controls() {
    let root = valid(
        r#"module comb;
    reg q, r;
    always @* q = a && b;
    always @(*) begin r = ~q; end
    always_latch if (gate) q <= d;
    always_comb begin
        if (a <= b) next = 1; else next = 0;
        unique case (op)
            2'b00, 2'b01: result = a + b;
            2'b10: result = a - b;
            default: result = 'x;
        endcase
        priority casez (s) 4'b1???: q = 1; default q = 0; endcase
        casex (sel) 1'bx: ; endcase
    end
endmodule"#,
    );
    let processes = nodes::<ast::AlwaysStmt>(&root);
    assert_eq!(processes.len(), 4);
    assert_eq!(processes[2].kind().unwrap().text(text), "always_latch");
    assert_eq!(processes[3].kind().unwrap().text(text), "always_comb");
    assert_eq!(nodes::<ast::RelationalExpr>(&root).len(), 1);
    let cases = nodes::<ast::CaseStmt>(&processes[3]);
    assert_eq!(cases.len(), 3);
    assert_eq!(cases[0].cases().len(), 3);
    assert_eq!(cases[1].kind().unwrap().text(text), "casez");
    assert_eq!(cases[2].kind().unwrap().text(text), "casex");
}

#[test]
fn packages_aggregates_enums_and_user_types() {
    let root = valid(
        r#"package types_pkg;
    localparam int N = 16;
    typedef enum logic [1:0] { IDLE, BUSY = 2'b10, DONE } state_t;
    typedef struct packed {
        logic valid;
        bit signed [N-1:0] data;
        state_t state;
    } packet_t;
    typedef union packed { int i; bit [31:0] raw; } word_t;
endpackage : types_pkg
import types_pkg::*;
module mem import types_pkg::packet_t; #(parameter type T = int) (input T d);
    packet_t packets [0:N-1];
    types_pkg::word_t buf_word;
    byte unsigned data [4][8];
    shortint s; longint l; integer i;
    real voltage = 1.2e-3;
    chandle handle; event ready; string msg = "ready";
    initial packets[i] = '{valid: 1, data: '0, state: IDLE};
endmodule"#,
    );
    let package = &nodes::<ast::PackageDecl>(&root)[0];
    assert_eq!(package.name().unwrap().text(text), "types_pkg");
    assert_eq!(nodes::<ast::TypedefDecl>(package).len(), 3);
    assert_eq!(nodes::<ast::Enumerator>(&root).len(), 3);
    assert_eq!(nodes::<ast::PatternExpr>(&root).len(), 1);
}

#[test]
fn interface_modports_and_program() {
    let root = valid(
        r#"interface bus_if #(parameter W = 8) (input bit clk);
    logic valid, ready;
    logic [W-1:0] data;
    modport master (input clk, ready, output valid, data),
            slave (input clk, valid, data, output ready);
endinterface : bus_if
program automatic test(bus_if.master bus);
    initial begin
        @(posedge bus.clk);
        bus.valid = 1;
        #1ns $display("data = %h", bus.data);
    end
    final $finish;
endprogram : test"#,
    );
    let interface = &nodes::<ast::InterfaceDecl>(&root)[0];
    assert_eq!(interface.name().unwrap().text(text), "bus_if");
    assert_eq!(nodes::<ast::Modport>(interface).len(), 2);
    assert_eq!(nodes::<ast::ProgramDecl>(&root).len(), 1);
}

#[test]
fn virtual_class_and_constraints() {
    let root = valid(
        r#"virtual class packet #(parameter W = 8) extends base #(W);
    rand bit [W-1:0] addr;
    randc int unsigned len;
    constraint legal {
        len inside {[1:64], 128};
        addr[1:0] == 0;
        if (len > 4) { addr != 0; } else addr == 0;
        solve len before addr;
        soft len dist {1 := 1, [2:8] :/ 3};
    }
    function new(input int n);
        super.new(n);
        this.len = n;
    endfunction
    virtual function bit ok();
        return len > 0;
    endfunction : ok
    pure virtual task send(input packet p);
endclass : packet"#,
    );
    let class = &nodes::<ast::ClassDecl>(&root)[0];
    assert_eq!(class.name().unwrap().text(text), "packet");
    assert_eq!(class.parent().unwrap().name().unwrap().text(text), "base");
    assert_eq!(nodes::<ast::FunctionDecl>(class).len(), 2);
    assert_eq!(nodes::<ast::ConstraintDecl>(&root).len(), 1);
    assert_eq!(nodes::<ast::InsideExpr>(&root).len(), 2);
}

#[test]
fn generate_and_instance_connections() {
    let root = valid(
        r#"module top;
    genvar i;
    generate
        for (i = 0; i < 4; i = i+1) begin : lanes
            mod #(.P(1)) u0 (.clk(clk), .a, .unused(), .*);
            if (i == 0) begin : first
                assign out[i] = in[i];
            end else begin
                cell_type #(8, 2) u1 (out[i], in[i]), u2 (a,, b);
            end
        end
    endgenerate
    for (genvar j = 0; j < W; ++j) begin : bits
        assign bus[j] = a[j] ^ b[j];
    end
endmodule"#,
    );
    assert_eq!(nodes::<ast::GenerateFor>(&root).len(), 2);
    assert_eq!(nodes::<ast::GenerateIf>(&root).len(), 1);
    assert_eq!(nodes::<ast::Instance>(&root).len(), 3);
    let inst = &nodes::<ast::ModuleInstantiation>(&root)[0];
    assert_eq!(inst.module().unwrap().text(text), "mod");
    let instance = inst.first().unwrap();
    assert_eq!(instance.name().unwrap().text(text), "u0");
    let args = instance
        .ports()
        .unwrap()
        .items()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let [
        ast::Argument::NamedConnection(clk),
        ast::Argument::NamedConnection(a),
        ast::Argument::NamedConnection(unused),
        ast::Argument::WildcardConnection(_),
    ] = args.as_slice()
    else {
        panic!("expected named and wildcard ports")
    };
    assert_eq!(clk.name().unwrap().text(text), "clk");
    assert!(matches!(clk.value(), Some(ast::Expr::NameExpr(_))));
    assert_eq!(a.name().unwrap().text(text), "a");
    assert_eq!(unused.name().unwrap().text(text), "unused");
    assert!(unused.value().is_none());
}

#[test]
fn delays_parallel_blocks_and_loops() {
    let root = valid(
        r#"module tb;
    timeunit 1ns / 1ps;
    event done;
    initial begin : run
        int i = 0;
        fork
            forever #5 clk = ~clk;
            begin repeat (3) @(posedge clk); -> done; end
        join_any
        disable fork;
        fork #10 a = 1; #20 b = 2; join
        fork wait (done_flag) $finish; join_none
        for (int j = 0; j < 8; j++) if (j == 3) continue;
        foreach (matrix[row,col]) matrix[row][col] = 0;
        while (i < 9) begin i++; if (stop) break; end
        do i--; while (i);
        @(a, b) q <= #1ns d;
        #0.5ns $finish(0);
    end : run
endmodule"#,
    );
    assert_eq!(nodes::<ast::ForkStmt>(&root).len(), 3);
    assert_eq!(nodes::<ast::LoopVariable>(&root).len(), 2);
    assert_eq!(nodes::<ast::DelayControl>(&root).len(), 5);
}

#[test]
fn generate_case_and_concatenated_lvalues() {
    let root = valid(
        r#"module shifter #(parameter W = 8, parameter MODE = 0);
    logic [W-1:0] a, result;
    logic carry;
    case (MODE)
        0: assign {carry, result} = {a, 1'b0};
`ifdef SHIFT_RIGHT
        1: assign {result, carry} = {1'b0, a};
`endif
        default: begin : passthrough
            assign result = enable ? a : {W{1'b0}};
        end
    endcase
    always_ff @(posedge clk)
        {carry, result} <= enable ? (a << 1) : result;
endmodule"#,
    );
    let case = &nodes::<ast::GenerateCase>(&root)[0];
    let entries = case.cases().collect::<Result<Vec<_>, _>>().unwrap();
    use ast::GenerateCaseEntry::{Directive, GenerateArm};
    assert!(matches!(
        entries.as_slice(),
        [
            GenerateArm(_),
            Directive(_),
            GenerateArm(_),
            Directive(_),
            GenerateArm(_)
        ]
    ));
    let process = &nodes::<ast::AlwaysStmt>(&root)[0];
    let assign = &nodes::<ast::Assignment>(process)[0];
    assert!(matches!(assign.lhs(), Ok(ast::Expr::ConcatExpr(_))));
    assert!(matches!(assign.rhs(), Ok(ast::Expr::ConditionalExpr(_))));
}

#[test]
fn subroutines_and_casts() {
    let root = valid(
        r#"package api;
    import "DPI-C" context function int sample(input int id);
    function automatic logic [7:0] low(input int value);
        return 8'(value);
    endfunction : low
    task print;
        input [7:0] data;
        $display("%h", data);
    endtask
endpackage
module main;
    import api::*;
    initial begin
        int x;
        x = sample(0);
        print(low(int'(x)));
        void'($urandom());
    end
endmodule"#,
    );
    assert_eq!(nodes::<ast::DpiDecl>(&root).len(), 1);
    let function = &nodes::<ast::FunctionDecl>(&root)[0];
    assert_eq!(function.name().unwrap().text(text), "low");
    assert_eq!(function.params().unwrap().items().len(), 1);
    assert_eq!(nodes::<ast::TaskDecl>(&root).len(), 1);
    assert_eq!(nodes::<ast::CastExpr>(&root).len(), 3);
}

#[test]
fn clocking_assertions_and_coverage() {
    let root = valid(
        r#"module monitor;
    clocking cb @(posedge clk);
        default input #1step output #0;
        input req, ack;
    endclocking
    sequence burst;
        req[*2] ##1 ack;
    endsequence
    property responds;
        @(posedge clk) disable iff (!rst_n) req |-> ##[1:3] ack;
    endproperty
    check_ack: assert property (responds) else $error("late");
    cover property (@(posedge clk) req |=> ack);
    covergroup traffic @(posedge clk);
        op: coverpoint opcode {
            bins read = {0, 1};
            bins write[] = {[2:7]};
            illegal_bins reserved = default;
        }
    endgroup
endmodule"#,
    );
    assert_eq!(nodes::<ast::ClockingDecl>(&root).len(), 1);
    assert_eq!(nodes::<ast::RepetitionExpr>(&root).len(), 1);
    assert_eq!(nodes::<ast::CycleDelay>(&root).len(), 2);
    assert_eq!(nodes::<ast::ImplicationExpr>(&root).len(), 2);
    assert_eq!(nodes::<ast::AssertionStmt>(&root).len(), 2);
    assert_eq!(nodes::<ast::CoverageBin>(&root).len(), 3);
}

#[test]
fn primitive_table_and_specify_paths() {
    let root = valid(
        r#"primitive mux2(y, a, b, sel);
    output y;
    input a, b, sel;
    table
        0 ? 0 : 0;
        1 ? 0 : 1;
        ? 0 1 : 0;
        ? 1 1 : 1;
    endtable
endprimitive
module timing(input clk, a, output y);
    specify
        specparam T = 2;
        (a => y) = (T, T);
        $setup(a, posedge clk, T);
    endspecify
endmodule"#,
    );
    let rows = nodes::<ast::TableEntry>(&root);
    assert_eq!(rows.len(), 4);
    let inputs = rows[0]
        .inputs()
        .map(|input| input.unwrap().symbol().unwrap().text(text).to_owned())
        .collect::<Vec<_>>();
    assert_eq!(inputs, ["0", "?", "0"]);
    assert_eq!(nodes::<ast::PathDecl>(&root).len(), 1);
    assert_eq!(nodes::<ast::TimingCheck>(&root).len(), 1);
}

#[test]
fn based_literals_and_indexed_part_selects() {
    let source = r#"module lanes;
    assign bus[i +: 8] = 8'hA5;
    assign lo = bus[i -: 8];
    assign hi = bus[15:8];
    initial mask = {'0, '1, 'x, 'Z, 4'b10?x, 12'o7_01, 16'sd42, 'hFF, 8 'sh F0};
endmodule"#;
    let root = valid(source);
    let literals = nodes::<ast::LiteralExpr>(&root);
    let values: Vec<_> = literals
        .iter()
        .map(|lit| lit.value().unwrap())
        .filter(|token| token.kind() == SyntaxKind::BasedNumber as u16)
        .map(|token| token.token_text_range(text).slice_str(source))
        .collect();
    assert_eq!(
        values,
        [
            "8'hA5", "'0", "'1", "'x", "'Z", "4'b10?x", "12'o7_01", "16'sd42", "'hFF", "8 'sh F0"
        ]
    );
    let indices = nodes::<ast::IndexTail>(&root);
    assert_eq!(indices.len(), 3);
    for (tail, op) in indices.iter().zip(["+:", "-:", ":"]) {
        assert_eq!(tail.op().unwrap().text(text), op);
        let width = tail.bound().unwrap();
        assert_eq!(width.syntax().text(text).trim(), "8");
    }
    assert!(matches!(indices[0].index(), Ok(ast::Expr::NameExpr(_))));
}

const DIRECTIVES: &str = r#"`timescale 1ns/1ps
`define ADD(a,b) ((a) + \
                  (b))
`include "common.svh"
`default_nettype none
module unit (
    input logic clk
`ifdef DEBUG
    , output logic trace
`endif
);
`ifdef DEBUG
    assign trace = `ADD(clk, 1'b1);
`elsif STUB
    assign trace = '0;
`else
    initial $display("路径");
`endif
endmodule
`undef ADD
`default_nettype wire
"#;

#[test]
fn directives_preserve_macro_lines_and_conditional_branches() {
    for source in [DIRECTIVES.to_owned(), DIRECTIVES.replace('\n', "\r\n")] {
        let root = valid(&source);
        let directives = nodes::<ast::Directive>(&root);
        assert_eq!(directives.len(), 12);
        assert_eq!(nodes::<ast::TimeValue>(&directives[0]).len(), 2);
        let definition = directives[1].syntax().text(text);
        assert!(definition.trim().starts_with("`define ADD(a,b)"));
        assert!(definition.trim().ends_with("(b))"));
        assert_eq!(nodes::<ast::Port>(&root).len(), 2);
        assert_eq!(nodes::<ast::ContinuousAssign>(&root).len(), 2);
        let invocation = &nodes::<ast::MacroInvocation>(&root)[0];
        assert_eq!(invocation.name().unwrap().text(text), "`ADD");
        assert_eq!(invocation.args().unwrap().items().len(), 2);
    }
}

#[test]
fn attributes_do_not_consume_multiplication_or_wildcard_events() {
    let root = valid(
        r#"(* keep_hierarchy = "yes" *) module annotated ((* pin *) input a);
    (* keep, size = 2 * W *) logic b;
    (* process *) always @(*) begin
        (* full_case *) case (a) default: b = a; endcase
    end
endmodule"#,
    );
    let specs = nodes::<ast::AttributeSpec>(&root);
    assert_eq!(specs.len(), 6);
    assert_eq!(specs[3].name().unwrap().text(text), "size");
    assert!(matches!(specs[3].value(), Some(ast::Expr::MulExpr(_))));
    assert_eq!(nodes::<ast::EventControl>(&root).len(), 1);
    assert_eq!(nodes::<ast::AttributedStmt>(&root).len(), 1);
}

#[test]
fn malformed_sources_are_diagnosed_without_losing_bytes() {
    for source in [
        "module broken(input logic a,",
        "module missing; always_ff @(posedge clk) begin if (en) q <=",
        "module m; assign out = bus[i +: ]; endmodule",
        "module m; assign x = 8'h; endmodule",
        "module m; (* keep = *) wire q; endmodule",
        "interface i; modport p(input a);",
        "package p; class c; function f(",
        "`timescale 1ns/",
        "module m; initial $display(\"unterminated",
        "module m; /* unfinished β",
        "endmodule ??? \r\n// tail\n",
    ] {
        let tree = parse_verilog(source);
        assert_eq!(tree.live_root.text(text), source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
    }
}

#[test]
fn recovery_preserves_the_next_module() {
    let source = "module broken; assign y = ; endmodule\nmodule ok; wire a; endmodule\n";
    let tree = parse_verilog(source);
    assert!(!tree.diagnostics.is_empty());
    assert_eq!(tree.live_root.text(text), source);
    let root = ast::SourceFile::cast(SyntaxNode::new_root(tree.live_root)).unwrap();
    let modules = nodes::<ast::ModuleDecl>(&root);
    assert_eq!(modules.len(), 2);
    assert_eq!(modules[1].name().unwrap().text(text), "ok");
    assert!(!modules[1].is_incomplete());
    assert_eq!(nodes::<ast::NetDecl>(&modules[1]).len(), 1);
}

#[test]
fn every_source_prefix_round_trips() {
    for source in [COUNTER, DIRECTIVES, " \t/* α */\r\n// 尾\n"] {
        for end in source
            .char_indices()
            .map(|(index, _)| index)
            .chain([source.len()])
        {
            let prefix = &source[..end];
            assert_eq!(parse_verilog(prefix).live_root.text(text), prefix);
        }
    }
}

#[test]
fn edited_process_matches_a_fresh_parse_and_reuses_its_neighbor() {
    let source = format!("{COUNTER}module other; always_comb d = a + b; endmodule\n");
    let before = parse_verilog(&source);
    let at = source.find("1'b1").unwrap() as u32;
    let edit = TextEdit {
        range: TextRange::new(TextSize(at), TextSize(at + 4)),
        replacement: "WIDTH - 1".into(),
    };
    let changed = edit.apply(&source);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = VerilogLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_verilog(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
    let neighbor = before.boundaries.entries.last().unwrap();
    assert!(neighbor.lex_range.start() > edit.range.end());
    let reused = actual.boundaries.entries.last().unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &neighbor.subtree.arena,
        &reused.subtree.arena
    ));
}

#[test]
fn highlight_token_categories_and_identifier_fields_have_exact_spans() {
    use lignin_std::highlight::{HighlightKind::*, HighlightStep::Field};

    let source = r#"// π
(* keep = "yes" *) module unit #(parameter W = 8) (input logic clk);
    always_ff @(posedge clk) q <= 8'hA5;
    child u (.data(q), .*);
    initial $display(q);
endmodule"#;
    let root = parse_verilog_root(source).unwrap();
    assert!(!root.is_incomplete());
    let table = VerilogLanguage::HIGHLIGHT;
    let tokens = (VerilogLanguage::PARSER.raw_tokens)(source);
    for (spelling, role) in [
        ("module", Keyword),
        ("logic", Type),
        ("always_ff", Keyword),
        ("<=", Operator),
        ("8'hA5", Number),
        ("\"yes\"", String),
        ("$display", Function),
        (";", Punctuation),
        ("q", Variable),
    ] {
        let token = tokens
            .iter()
            .find(|tok| &source[tok.range.clone()] == spelling)
            .unwrap();
        assert_eq!(table.tokens[token.kind as usize], Some(role), "{spelling}");
    }

    // Use real parent slots so a change in the generated AST also checks the rule paths.
    for (token, spelling, role) in [
        (
            nodes::<ast::AttributeSpec>(&root)[0].name().unwrap(),
            "keep",
            Attribute,
        ),
        (
            nodes::<ast::ModuleDecl>(&root)[0].name().unwrap(),
            "unit",
            Type,
        ),
        (
            nodes::<ast::Parameter>(&root)[0].name().unwrap(),
            "W",
            Parameter,
        ),
        (
            nodes::<ast::Port>(&root)[0].name().unwrap(),
            "clk",
            Parameter,
        ),
        (
            nodes::<ast::ModuleInstantiation>(&root)[0]
                .module()
                .unwrap(),
            "child",
            Type,
        ),
        (
            nodes::<ast::NamedConnection>(&root)[0].name().unwrap(),
            "data",
            Property,
        ),
    ] {
        assert_eq!(token.token_text_range(text).slice_str(source), spelling);
        let field = Field(
            token.parent().kind(),
            token.parent_slot_index() as u16,
            None,
        );
        let rule = table
            .rules
            .iter()
            .find(|rule| rule.token == Some(token.kind()) && rule.path == [field])
            .unwrap();
        assert_eq!(rule.role, Some(role), "{spelling}");
    }
}

#[cfg(feature = "ql")]
#[test]
fn rewrite_templates_respect_verilog_precedence_and_statement_syntax() {
    use lignin_ql::render_native_template;
    use lignin_std::{StaticSyntaxAdapter, TemplateSigil};
    use std::collections::BTreeMap;

    let driver = StaticSyntaxAdapter::<VerilogLanguage>::default();
    let bindings = BTreeMap::from([("?value".into(), "a + b".into())]);
    let render =
        |template| render_native_template(&driver, template, &TemplateSigil::default(), &bindings);
    assert_eq!(render("q <= $?value * 2;").unwrap(), "q <= (a + b) * 2;");
    assert_eq!(render("$?value << 1").unwrap(), "a + b << 1");
    assert!(render("q <= $?value * ;").is_err());
}

#[cfg(feature = "workspace")]
#[test]
fn query_and_rewrite_a_call_in_a_module() {
    use lignin_db::{DatalogSession, RootKind, VfsPath, Workspace, rewrite};
    use lignin_ql::parse_ligq;

    let mut ws = Workspace::new();
    let lang = ws.register::<VerilogLanguage>().unwrap();
    let path = "top.sv";
    let source = "module top; assign y = inc(a) * 2; /* keep */ assign z = dec(b); endmodule\n";
    valid(source);
    let file = ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, source);
    let program = parse_ligq(
        r#"
        (query
          (match ?mod (verilog::ModuleDecl name: "top"))
          (emit-diagnostic :kind "top" :node ?mod))
        (query
          (match ?call (CallExpr callee: "inc" args: (?arg)))
          (emit-diagnostic :kind "increment" :node ?call))
        (rewrite inline-increment
          (when (match ?call (CallExpr callee: "inc" args: (?arg))))
          (replace ?call "$?arg + 1"))
    "#,
    )
    .unwrap();
    assert_eq!(program.queries.len(), 2);
    let session = DatalogSession::run_program(&ws.snapshot(), &program).unwrap();
    for query in &program.queries {
        assert_eq!(
            session.engine.relation_len(&query.rule.head.predicate),
            1,
            "{query:?}"
        );
    }
    let changes = rewrite::plan(&mut ws, &[(file, path.into(), lang)], &program).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].file, file);
    let expected = source.replace("inc(a)", "(a + 1)");
    assert_eq!(changes[0].text.as_ref(), expected);
    valid(&expected);
}
