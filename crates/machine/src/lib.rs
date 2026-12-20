//! Machine control: configuration, trajectory planning, motion backends and
//! the controller that ties them to the G-code interpreter.

pub mod atc;
pub mod backend;
pub mod config;
pub mod controller;
pub mod mach3;
pub mod planner;
pub mod probing;
pub mod runfrom;
pub mod setterhome;
pub mod sim;
pub mod store;
pub mod trip;

pub use atc::{AtcSettings, AtcState, Pocket, PocketKind};
pub use backend::{Backend, BoardInfo, Outputs, Status};
pub use config::{AxisConfig, HomeMethod, Input, InputRow, MachineConfig, MonitorSettings, Renderer, BOARD_INPUT_PINS, ToolChangeSettings, WashDownSettings};
pub use controller::{
    AutoChangeView, CalibrateStage, CalibrateView, Command, HomeTestView, home_test_stats, ProbeCalShape, ProbeCalStage, ProbeCalTarget, ProbeCalView, Controller, ControllerHandle, SnapshotTap, FindStockStage, FindStockView, FindViseStage, FindViseView, ProbeChecksView, ProbeRetryView, Mode, Snapshot, StockFound, ToolChangeStage,
    ToolChangeView, STOCK_REFERENCE,
};
pub use setterhome::{SetterHomeSettings, SetterTouch};
pub use probing::{FindStockSettings, ProbeCalibration, ViseLocation, ViseSettings, ProbeJob, ProbeSettings, ToolSetter, ZReference};
