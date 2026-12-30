# Analog regression circuit

`qa-analog-cloud-v5.json` is a synthetic Desktop test design saved in Tokito schematic format. The inspection example and editor tests use the same circuit to check connectivity, edit capture and replay. The UUIDs and BOM links identify test objects and catalog parts. Keep the identifiers stable when comparing against the [expected editor state](../golden/remote_change_lands.json).

The design embeds converted symbol data for `Device:R`, `Device:C`, `Connector:Conn_01x02_Pin` and `Amplifier_Operational:MCP6001U` so the design opens offline. The snapshot does not record the upstream library revision. The [KiCad symbol libraries](https://gitlab.com/kicad/libraries/kicad-symbols) are credited to the KiCad library contributors under [CC BY-SA 4.0 with the electronic design exception](https://www.kicad.org/libraries/license/). The exception covers use in a design. Consult the library terms before redistributing individual symbols.
