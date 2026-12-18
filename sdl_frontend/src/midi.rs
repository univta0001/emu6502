// MIDI bridge for sdl_frontend using midir
// Handles native MIDI input/output and bridges to/from the emulated Passport card

use midir::{
    Ignore, MidiInput, MidiInputConnection, MidiInputPort, MidiOutput, MidiOutputConnection,
    MidiOutputPort,
};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};

/// MIDI message from the emulated card to native output
#[derive(Debug, Clone)]
pub struct MidiOutMessage {
    pub data: Vec<u8>,
}

/// What the UI asks the emulator thread to do with the `MidiBridge`.
///
/// The bridge is never shared: it is moved into the emulator thread when the
/// thread starts, because that is the thread that drains input, queues output
/// and runs the framer every frame. The UI thread therefore cannot touch it
/// either - it sends one of these instead, and the emulator applies it at the
/// top of its frame loop before publishing the resulting connection status
/// back through `EmuShared` (as atomics, never under a lock).
#[derive(Debug, Clone, Copy)]
pub enum MidiCommand {
    /// Connect to these ports (`None` = "Disconnected"). A connect always
    /// disconnects both sides first, so this single command covers every
    /// combination the Settings dialogs can ask for.
    Connect {
        input: Option<usize>,
        output: Option<usize>,
    },
}

/// MIDI message framer: assembles complete MIDI messages from byte stream
/// MIDI messages are framed by status bytes (>= 0x80). Running status is supported.
struct MidiFramer {
    buffer: Vec<u8>,
    running_status: Option<u8>,
    expected_data: usize,
}

impl MidiFramer {
    fn new() -> Self {
        MidiFramer {
            buffer: Vec::new(),
            running_status: None,
            expected_data: 0,
        }
    }

    /// Add a byte and return completed messages
    fn push(&mut self, byte: u8) -> Vec<Vec<u8>> {
        let mut completed = Vec::new();

        if byte & 0x80 != 0 {
            // Status byte
            self.buffer.clear();
            self.buffer.push(byte);

            match byte {
                0xF0 => {
                    // SysEx start - variable length, ends with 0xF7
                    self.running_status = None;
                    self.expected_data = usize::MAX;
                }
                0xF1..=0xF3 => {
                    // System common: MTC, Song Position, Song Select - 1 or 2 data bytes
                    self.running_status = None;
                    self.expected_data = if byte == 0xF2 { 2 } else { 1 };
                }
                0xF4..=0xF5 => {
                    // Undefined/reserved
                    self.running_status = None;
                    self.expected_data = 0;
                }
                0xF6 => {
                    // Tune Request - no data
                    self.running_status = None;
                    self.expected_data = 0;
                }
                0xF7 => {
                    // End of SysEx
                    self.running_status = None;
                    self.expected_data = 0;
                }
                0xF8..=0xFF => {
                    // System real-time - single byte, no data, don't affect running status
                    completed.push(vec![byte]);
                    return completed;
                }
                _ => {
                    // Channel voice messages (0x80-0xEF)
                    self.running_status = Some(byte);
                    let msg_type = byte & 0xF0;
                    self.expected_data = match msg_type {
                        0x80 | 0x90 | 0xA0 | 0xB0 | 0xE0 => 2, // Note Off, On, Aftertouch, CC, Pitch Bend
                        0xC0 | 0xD0 => 1,                      // Program Change, Channel Pressure
                        _ => 0,
                    };
                }
            }
        } else {
            // Data byte
            if self.buffer.is_empty() {
                // No preceding status - drop or use running status
                if let Some(rs) = self.running_status {
                    self.buffer.push(rs);
                    self.buffer.push(byte);
                } else {
                    // Orphan data byte, drop
                    return completed;
                }
            } else {
                self.buffer.push(byte);
            }

            if self.expected_data != usize::MAX && self.buffer.len() - 1 >= self.expected_data {
                completed.push(self.buffer.clone());
                self.buffer.clear();
            }
        }

        // Check for SysEx end
        if self.expected_data == usize::MAX {
            if byte == 0xF7 {
                completed.push(self.buffer.clone());
                self.buffer.clear();
                self.expected_data = 0;
            }
        }

        completed
    }
}

/// MIDI bridge connecting native MIDI ports to the emulated Passport card
pub struct MidiBridge {
    // Input: native -> emulated
    in_tx: Sender<Vec<u8>>,
    in_rx: Receiver<Vec<u8>>,
    _in_conn: Option<MidiInputConnection<()>>,

    // Output: emulated -> native
    out_tx: Sender<MidiOutMessage>,
    out_rx: Receiver<MidiOutMessage>,
    _out_conn: Option<MidiOutputConnection>,
    out_framer: MidiFramer,

    // Port info for UI
    pub input_ports: Vec<MidiInputPort>,
    pub output_ports: Vec<MidiOutputPort>,
    pub selected_input: Option<usize>,
    pub selected_output: Option<usize>,
}

impl MidiBridge {
    pub fn new() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let (in_tx, in_rx) = channel();
        let (out_tx, out_rx) = channel();

        let mut midi_in = MidiInput::new("emu6502-midi-in")?;
        midi_in.ignore(Ignore::None);

        let midi_out = MidiOutput::new("emu6502-midi-out")?;

        let input_ports = midi_in.ports();
        let output_ports = midi_out.ports();

        Ok(MidiBridge {
            in_tx,
            in_rx,
            _in_conn: None,
            out_tx,
            out_rx,
            _out_conn: None,
            out_framer: MidiFramer::new(),
            input_ports,
            output_ports,
            selected_input: None,
            selected_output: None,
        })
    }

    /// Connect to selected input port
    pub fn connect_input(
        &mut self,
        port_index: usize,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if port_index >= self.input_ports.len() {
            return Err("Invalid input port index".into());
        }

        let port = &self.input_ports[port_index];
        let port_name = MidiInput::new("emu6502-midi-in")?.port_name(port)?;

        let in_tx = self.in_tx.clone();
        let conn = MidiInput::new("emu6502-midi-in")?
            .connect(
                port,
                &format!("emu6502-{}", port_name),
                move |_timestamp, data, _| {
                    // Send raw MIDI bytes to emulated card
                    let _ = in_tx.send(data.to_vec());
                },
                (),
            )
            .map_err(|e| e.to_string())?;

        self._in_conn = Some(conn);
        self.selected_input = Some(port_index);
        Ok(())
    }

    /// Connect to selected output port
    pub fn connect_output(
        &mut self,
        port_index: usize,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if port_index >= self.output_ports.len() {
            return Err("Invalid output port index".into());
        }

        let port = &self.output_ports[port_index];
        let port_name = MidiOutput::new("emu6502-midi-out")?.port_name(port)?;

        let conn = MidiOutput::new("emu6502-midi-out")?
            .connect(port, &format!("emu6502-{}", port_name))
            .map_err(|e| e.to_string())?;

        self._out_conn = Some(conn);
        self.selected_output = Some(port_index);
        Ok(())
    }

    /// Disconnect input
    pub fn disconnect_input(&mut self) {
        if let Some(conn) = self._in_conn.take() {
            let _ = conn.close();
        }
        self.selected_input = None;
    }

    /// Disconnect output
    pub fn disconnect_output(&mut self) {
        if let Some(conn) = self._out_conn.take() {
            let _ = conn.close();
        }
        self.selected_output = None;
    }

    /// Get input port names for UI
    pub fn input_port_names(&self) -> Vec<String> {
        let Ok(mut midi_in) = MidiInput::new("emu6502-midi-enumerate") else {
            return Vec::new();
        };
        midi_in.ignore(Ignore::None);
        self.input_ports
            .iter()
            .filter_map(|port| midi_in.port_name(port).ok())
            .collect()
    }

    /// Get output port names for UI
    pub fn output_port_names(&self) -> Vec<String> {
        let Ok(midi_out) = MidiOutput::new("emu6502-midi-enumerate") else {
            return Vec::new();
        };
        self.output_ports
            .iter()
            .filter_map(|port| midi_out.port_name(port).ok())
            .collect()
    }

    /// Drain incoming MIDI messages (called from emulator thread under CPU lock)
    pub fn drain_input(&self) -> Vec<Vec<u8>> {
        let mut messages = Vec::new();
        loop {
            match self.in_rx.try_recv() {
                Ok(data) => messages.push(data),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        messages
    }

    /// Send MIDI output message from emulated card (called from emulator thread under CPU lock)
    pub fn send_output(&self, data: Vec<u8>) {
        let _ = self.out_tx.send(MidiOutMessage { data });
    }

    /// Process outgoing MIDI messages (called from emulator thread after releasing CPU lock)
    pub fn process_output(&mut self) {
        if let Some(conn) = &mut self._out_conn {
            while let Ok(msg) = self.out_rx.try_recv() {
                for byte in msg.data {
                    for complete_msg in self.out_framer.push(byte) {
                        let _ = conn.send(&complete_msg);
                    }
                }
            }
        }
    }

    /// Check if input is connected
    pub fn is_input_connected(&self) -> bool {
        self._in_conn.is_some()
    }

    /// Check if output is connected
    pub fn is_output_connected(&self) -> bool {
        self._out_conn.is_some()
    }
}

impl Default for MidiBridge {
    fn default() -> Self {
        Self::new().unwrap_or_else(|_| MidiBridge {
            in_tx: channel().0,
            in_rx: channel().1,
            _in_conn: None,
            out_tx: channel().0,
            out_rx: channel().1,
            _out_conn: None,
            out_framer: MidiFramer::new(),
            input_ports: Vec::new(),
            output_ports: Vec::new(),
            selected_input: None,
            selected_output: None,
        })
    }
}
