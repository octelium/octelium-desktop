// Copyright Octelium Labs, LLC. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The C ABI types of liboctelium. They must be kept identical to
//! `include/octelium.h`.

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_void};

pub const OCTELIUM_ABI_VERSION_MAJOR: u32 = 6;
pub const OCTELIUM_ABI_VERSION_MINOR: u32 = 0;
pub const OCTELIUM_ABI_VERSION: u32 =
    (OCTELIUM_ABI_VERSION_MAJOR << 16) | OCTELIUM_ABI_VERSION_MINOR;

pub const OCTELIUM_OK: i32 = 0;
pub const OCTELIUM_ERR_INVALID_ARGUMENT: i32 = 1;
pub const OCTELIUM_ERR_INVALID_STATE: i32 = 2;
pub const OCTELIUM_ERR_NOT_FOUND: i32 = 3;
pub const OCTELIUM_ERR_UNSUPPORTED: i32 = 4;
pub const OCTELIUM_ERR_UNAUTHENTICATED: i32 = 5;
pub const OCTELIUM_ERR_UNAVAILABLE: i32 = 6;
pub const OCTELIUM_ERR_PLATFORM: i32 = 7;
pub const OCTELIUM_ERR_TRANSPORT: i32 = 8;
pub const OCTELIUM_ERR_TIMEOUT: i32 = 9;
pub const OCTELIUM_ERR_INTERNAL: i32 = 10;

pub const OCTELIUM_PLATFORM_HOST: u32 = 0;
pub const OCTELIUM_PLATFORM_NATIVE: u32 = 1;

pub const OCTELIUM_LOG_LEVEL_UNSPECIFIED: u32 = 0;
pub const OCTELIUM_LOG_LEVEL_DEBUG: u32 = 1;
pub const OCTELIUM_LOG_LEVEL_INFO: u32 = 2;
pub const OCTELIUM_LOG_LEVEL_WARN: u32 = 3;
pub const OCTELIUM_LOG_LEVEL_ERROR: u32 = 4;

pub const OCTELIUM_TUNNEL_MODE_WIREGUARD: u32 = 0;
pub const OCTELIUM_TUNNEL_MODE_QUICV0: u32 = 1;

pub const OCTELIUM_IMPLEMENTATION_MODE_DEFAULT: u32 = 0;
pub const OCTELIUM_IMPLEMENTATION_MODE_KERNEL: u32 = 1;
pub const OCTELIUM_IMPLEMENTATION_MODE_TUN: u32 = 2;

pub const OCTELIUM_L3_MODE_BOTH: u32 = 0;
pub const OCTELIUM_L3_MODE_V4: u32 = 1;
pub const OCTELIUM_L3_MODE_V6: u32 = 2;

pub const OCTELIUM_DNS_MODE_DEFAULT: u32 = 0;
pub const OCTELIUM_DNS_MODE_DISABLED: u32 = 1;
pub const OCTELIUM_DNS_MODE_FULL: u32 = 2;

pub const OCTELIUM_STATE_IDLE: u32 = 0;
pub const OCTELIUM_STATE_CONNECTING: u32 = 1;
pub const OCTELIUM_STATE_CONNECTED: u32 = 2;
pub const OCTELIUM_STATE_RECONNECTING: u32 = 3;
pub const OCTELIUM_STATE_FAILED: u32 = 4;

pub const OCTELIUM_EVENT_STATE: u32 = 1;
pub const OCTELIUM_EVENT_LOG: u32 = 2;
pub const OCTELIUM_EVENT_NETWORK: u32 = 3;

pub const OCTELIUM_REQUEST_APPLY_NETWORK_CONFIG: u32 = 1;
pub const OCTELIUM_REQUEST_GET_ACCESS_TOKEN: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_dual_stack_network_t {
    pub v4: *const c_char,
    pub v6: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_gateway_wireguard_t {
    pub public_key: *const c_char,
    pub port: i32,
    pub keepalive_seconds: i32,
    pub use_preshared_key: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_gateway_quicv0_t {
    pub port: i32,
    pub keepalive_seconds: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_gateway_t {
    pub id: *const c_char,
    pub hostname: *const c_char,
    pub addresses: *const *const c_char,
    pub addresses_len: usize,
    pub cidrs: *const *const c_char,
    pub cidrs_len: usize,
    pub wireguard: *const octelium_gateway_wireguard_t,
    pub quicv0: *const octelium_gateway_quicv0_t,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_connection_state_t {
    pub mtu: i32,
    pub l3_mode: u32,
    pub x25519_key: *const u8,
    pub x25519_key_len: usize,
    pub wireguard_preshared_key_root: *const u8,
    pub wireguard_preshared_key_root_len: usize,
    pub addresses: *const octelium_dual_stack_network_t,
    pub addresses_len: usize,
    pub gateways: *const octelium_gateway_t,
    pub gateways_len: usize,
    pub dns_servers: *const *const c_char,
    pub dns_servers_len: usize,
    pub cidr: octelium_dual_stack_network_t,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_preferences_t {
    pub tunnel_mode: u32,
    pub implementation_mode: u32,
    pub dns_mode: u32,
    pub mtu: i32,
    pub keepalive_seconds: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_config_t {
    pub domain: *const c_char,
    pub state: *const octelium_connection_state_t,
    pub preferences: *const octelium_preferences_t,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_network_state_t {
    pub is_available: u8,
    pub id: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_prefix_t {
    pub address: *const c_char,
    pub prefix_len: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_dns_config_t {
    pub servers: *const *const c_char,
    pub servers_len: usize,
    pub search_domains: *const *const c_char,
    pub search_domains_len: usize,
    pub match_domains: *const *const c_char,
    pub match_domains_len: usize,
    pub match_all_domains: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_network_config_t {
    pub generation: u64,
    pub addresses: *const octelium_prefix_t,
    pub addresses_len: usize,
    pub routes: *const octelium_prefix_t,
    pub routes_len: usize,
    pub dns: *const octelium_dns_config_t,
    pub mtu: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_request_t {
    pub typ: u32,
    pub network_config: *const octelium_network_config_t,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_response_t {
    pub result: i32,
    pub message: *const c_char,
    pub tun_fd: i32,
    pub access_token: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_network_info_t {
    pub device_name: *const c_char,
    pub implementation_mode: u32,
    pub mtu: u32,
    pub is_dns_configured: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_event_t {
    pub typ: u32,
    pub state: u32,
    pub error: i32,
    pub log_level: u32,
    pub created_at: i64,
    pub revision: u64,
    pub message: *const c_char,
    pub network_info: *const octelium_network_info_t,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct octelium_stats_t {
    pub state: u32,
    pub gateways: u32,
    pub connected_gateways: u32,
    pub revision: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub tx_dropped_packets: u64,
    pub rx_dropped_packets: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_packet_t {
    pub data: *const u8,
    pub len: usize,
}

pub type octelium_event_fn = unsafe extern "C" fn(ctx: *mut c_void, event: *const octelium_event_t);

pub type octelium_request_fn =
    unsafe extern "C" fn(ctx: *mut c_void, request_id: u64, request: *const octelium_request_t);

pub type octelium_protect_socket_fn = unsafe extern "C" fn(ctx: *mut c_void, socket: isize) -> i32;

pub type octelium_read_packets_fn = unsafe extern "C" fn(ctx: *mut c_void);

pub type octelium_write_packets_fn =
    unsafe extern "C" fn(ctx: *mut c_void, packets: *const octelium_packet_t, packets_len: usize);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct octelium_tunnel_opts_t {
    pub ctx: *mut c_void,
    pub on_event: Option<octelium_event_fn>,
    pub on_request: Option<octelium_request_fn>,
    pub protect_socket: Option<octelium_protect_socket_fn>,
    pub read_packets: Option<octelium_read_packets_fn>,
    pub write_packets: Option<octelium_write_packets_fn>,
    pub platform: u32,
    pub log_level: u32,
    pub device_name: *const c_char,
    pub root_certs: *const c_char,
    pub insecure_tls: u8,
}

pub type octelium_abi_version_fn = unsafe extern "C" fn() -> u32;

pub type octelium_version_fn = unsafe extern "C" fn() -> *const c_char;

pub type octelium_last_error_fn = unsafe extern "C" fn() -> *const c_char;

pub type octelium_tunnel_new_fn = unsafe extern "C" fn(
    abi_version: u32,
    opts: *const octelium_tunnel_opts_t,
    tunnel: *mut u64,
) -> i32;

pub type octelium_tunnel_set_config_fn =
    unsafe extern "C" fn(tunnel: u64, config: *const octelium_config_t, revision: *mut u64) -> i32;

pub type octelium_tunnel_set_network_state_fn =
    unsafe extern "C" fn(tunnel: u64, state: *const octelium_network_state_t) -> i32;

pub type octelium_tunnel_complete_request_fn =
    unsafe extern "C" fn(tunnel: u64, request_id: u64, response: *const octelium_response_t) -> i32;

pub type octelium_tunnel_send_packets_fn =
    unsafe extern "C" fn(tunnel: u64, packets: *const octelium_packet_t, packets_len: usize) -> i32;

pub type octelium_tunnel_get_stats_fn =
    unsafe extern "C" fn(tunnel: u64, stats: *mut octelium_stats_t) -> i32;

pub type octelium_tunnel_free_fn = unsafe extern "C" fn(tunnel: u64);

pub type octelium_cleanup_fn = unsafe extern "C" fn() -> i32;
