-- This Source Code Form is subject to the terms of the Mozilla Public
-- License, v. 2.0. If a copy of the MPL was not distributed with this file,
-- You can obtain one at http://mozilla.org/MPL/2.0/.

-- A VHDL package that the SystemVerilog module `Counter` imports through its SystemVerilog view,
-- by the spelling of its declaration.

package Cfg_Pkg is
  constant STEP : integer := 2;
end package;
