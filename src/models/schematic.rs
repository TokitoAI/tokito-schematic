use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplaceSchematic {
    pub instances: Vec<SchematicInstanceInput>,
    pub nets: Vec<SchematicNetInput>,
    pub pins: Vec<SchematicPinInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchematicInstanceInput {
    pub id: Option<Uuid>,
    pub part_id: Option<Uuid>,
    pub ref_des: String,
    pub position: Option<Position>,
    #[serde(default)]
    pub rotation: f64,
    #[serde(default)]
    pub meta: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchematicNetInput {
    pub id: Option<Uuid>,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchematicPinInput {
    pub instance_ref: String,
    pub pin_name: String,
    pub net_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Position {
    pub x: f64,
    pub y: f64,
}
