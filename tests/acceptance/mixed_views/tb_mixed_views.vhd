-- This Source Code Form is subject to the terms of the Mozilla Public
-- License, v. 2.0. If a copy of the MPL was not distributed with this file,
-- You can obtain one at http://mozilla.org/MPL/2.0/.

-- Instantiates the SystemVerilog module `rtl.Counter` through its VHDL view and uses the
-- SystemVerilog package `rtl.types_pkg` through its VHDL view, by a use clause and by an expanded
-- name. The testbench compiles only if VUnit compiles library `cfg` before library `rtl`, and
-- `rtl` before this file.

library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;

library vunit_lib;
context vunit_lib.vunit_context;

library cfg;
use cfg.Cfg_Pkg.all;

library rtl;
use rtl.types_pkg.all;

entity tb_mixed_views is
  generic (
    runner_cfg : string);
end entity;

architecture a of tb_mixed_views is
  signal clk : std_logic := '0';
  signal q : std_logic_vector(7 downto 0);
begin
  dut : entity rtl.counter
    port map (
      clk => clk,
      q => q);

  main : process
  begin
    test_runner_setup(runner, runner_cfg);
    wait for 1 ns;
    for edge in 1 to rtl.types_pkg.EDGES loop
      clk <= '1';
      wait for 1 ns;
      clk <= '0';
      wait for 1 ns;
    end loop;
    check_equal(to_integer(unsigned(q)), EDGES * STEP, "count after the edges");
    test_runner_cleanup(runner);
  end process;
end architecture;
