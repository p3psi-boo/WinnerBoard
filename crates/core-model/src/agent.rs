use std::{io, str::FromStr};

use serde::{Deserialize, Serialize, de::value};

use crate::{MAX_SNAPSHOT_SIZE, PROTOCOL_VERSION, Scope, WindowId, WorkspaceId, delta::write_json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentPermission {
    Status,
    Desks,
    Windows,
    Display,
    Tasks,
    Commands,
    Selection,
}

impl FromStr for AgentPermission {
    type Err = value::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(value::StrDeserializer::new(value))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPrompt {
    pub id: u32,
    pub prompt: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum AgentAction {
    ActivateWorkspace(WorkspaceId),
    FocusWindow(WindowId),
    CreateDisplay {
        workspace: WorkspaceId,
        size: [i32; 2],
    },
    AgentCommands(Vec<(String, String)>),
    AgentPrompt(AgentPrompt),
    AgentTask {
        name: String,
        status: String,
        progress: Option<u8>,
    },
}

#[derive(PartialEq, Serialize)]
pub struct AgentStatus {
    pub battery: Option<u8>,
    pub charging: bool,
    pub connection: Option<String>,
}

#[derive(PartialEq, Serialize)]
pub struct AgentDesk {
    pub id: WorkspaceId,
    pub name: String,
    pub active: bool,
}

#[derive(PartialEq, Serialize)]
pub struct AgentWindow {
    pub id: WindowId,
    pub title: String,
}

#[derive(Default)]
pub struct AgentState {
    pub status: Option<AgentStatus>,
    pub desks: Option<Vec<AgentDesk>>,
    pub windows: Option<Vec<AgentWindow>>,
}

#[derive(Serialize)]
struct Frame<'a> {
    version: u16,
    scope: Scope,
    sequence: u64,
    #[serde(flatten)]
    message: Message<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Message<'a> {
    State {
        #[serde(skip_serializing_if = "Option::is_none")]
        permissions: Option<&'a [AgentPermission]>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<&'a AgentStatus>,
        #[serde(skip_serializing_if = "Option::is_none")]
        desks: Option<&'a [AgentDesk]>,
        #[serde(skip_serializing_if = "Option::is_none")]
        windows: Option<&'a [AgentWindow]>,
    },
    Event(&'a AgentEvent),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentEvent {
    Invoke(String),
    Selection(String),
    Decision { id: u32, approved: bool },
}

#[derive(Default)]
pub struct AgentEncoder {
    sequence: u64,
    previous: AgentState,
    buffer: Vec<u8>,
}

impl AgentEncoder {
    pub fn update(
        &mut self,
        scope: Scope,
        permissions: &[AgentPermission],
        state: AgentState,
        output: &mut Vec<u8>,
    ) -> io::Result<()> {
        let status = state
            .status
            .as_ref()
            .filter(|_| state.status != self.previous.status);
        let desks = state
            .desks
            .as_deref()
            .filter(|_| state.desks != self.previous.desks);
        let windows = state
            .windows
            .as_deref()
            .filter(|_| state.windows != self.previous.windows);
        if self.sequence != 0 && status.is_none() && desks.is_none() && windows.is_none() {
            return Ok(());
        }
        self.append(
            scope,
            Message::State {
                permissions: (self.sequence == 0).then_some(permissions),
                status,
                desks,
                windows,
            },
            output,
        )?;
        self.previous = state;
        Ok(())
    }

    #[deprecated(note = "Use AgentEncoder::event with AgentEvent::Invoke")]
    pub fn invoke(&mut self, scope: Scope, invoke: &str, output: &mut Vec<u8>) -> io::Result<()> {
        self.event(scope, &AgentEvent::Invoke(invoke.to_owned()), output)
    }

    pub fn event(
        &mut self,
        scope: Scope,
        event: &AgentEvent,
        output: &mut Vec<u8>,
    ) -> io::Result<()> {
        self.append(scope, Message::Event(event), output)
    }

    fn append(
        &mut self,
        scope: Scope,
        message: Message<'_>,
        output: &mut Vec<u8>,
    ) -> io::Result<()> {
        if self.sequence >= (1 << 53) - 1 {
            return Err(io::Error::other("Agent sequence exhausted"));
        }
        let frame = Frame {
            version: PROTOCOL_VERSION,
            scope,
            sequence: self.sequence + 1,
            message,
        };
        self.buffer.resize(MAX_SNAPSHOT_SIZE - 1, 0);
        let len = write_json(&frame, &mut self.buffer)?
            .ok_or_else(|| io::Error::other("Agent frame too long"))?;
        output.extend_from_slice(&self.buffer[..len]);
        output.push(b'\n');
        self.sequence = frame.sequence;
        Ok(())
    }
}
