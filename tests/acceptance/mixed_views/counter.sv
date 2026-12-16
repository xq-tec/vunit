// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

// A module that the testbench instantiates through its VHDL view, as `entity rtl.counter`, which
// matches the module only in case. It counts in steps of the VHDL package `Cfg_Pkg` of library
// `cfg`, which the derived SystemVerilog dependencies of library `rtl` find.

module Counter (
  input  logic       clk,
  output logic [7:0] q
);
  import Cfg_Pkg::*;

  initial q = '0;

  always @(posedge clk) q <= q + 8'(STEP);
endmodule
