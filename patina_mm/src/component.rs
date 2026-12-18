//! Management Mode (MM) Components
//!
//! These components interact with MM from the DXE environment. [`sw_mmi_manager::SwMmiManager`] provides the
//! `SwMmiTrigger` service, which [`communicator::MmCommunicator`] uses to exchange messages with MM.
//! [`mm_records::MmRecordCollector`] uses the resulting `MmCommunication` service to collect MM performance records.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
pub mod communicator;
pub mod mm_records;
pub mod sw_mmi_manager;
