#pragma once

#include <cstdint>
#include <memory>
#include <mutex>
#include <string>
#include <unordered_map>
#include <utility>
#include <vector>

#include "rust/cxx.h"

namespace libtorrent_bridge {

struct SessionConfig;
struct CreateTorrentOptions;
struct CreatedTorrent;
struct AddTorrentOptions;
struct TorrentStatusInfo;
struct DhtMutableItem;
struct DhtScrapeResult;

class BridgeSession {
public:
    explicit BridgeSession(const SessionConfig& cfg);
    ~BridgeSession();

    BridgeSession(const BridgeSession&) = delete;
    BridgeSession& operator=(const BridgeSession&) = delete;

    uint16_t listen_port() const;

    void pause_session() const;
    void resume_session() const;
    bool is_session_paused() const;
    bool is_i2p_only() const noexcept;
    bool is_proxied() const noexcept;
    bool has_outgoing_interface() const noexcept;
    bool torrent_is_i2p(int64_t handle_id) const;
    rust::Vec<rust::String> pop_i2p_errors() const;

    int64_t add_torrent_bytes(rust::Slice<const uint8_t> torrent_bytes,
                              const AddTorrentOptions& opts) const;

    int64_t add_magnet_uri(rust::Str magnet_uri,
                           const AddTorrentOptions& opts) const;

    void remove_torrent(int64_t handle_id, bool delete_files) const;

    void pause_torrent(int64_t handle_id) const;

    void resume_torrent(int64_t handle_id) const;

    void set_all_piece_priorities(int64_t handle_id, uint8_t priority) const;

    void prioritize_piece_range(int64_t handle_id,
                                uint32_t start_piece,
                                uint32_t end_piece,
                                uint8_t priority) const;

    bool have_piece(int64_t handle_id, uint32_t piece_index) const;

    bool have_piece_range(int64_t handle_id,
                          uint32_t start_piece,
                          uint32_t end_piece) const;

    rust::Vec<uint8_t> read_piece_blocking(int64_t handle_id,
                                           uint32_t piece_index,
                                           uint32_t timeout_ms) const;

    void connect_peer(int64_t handle_id, rust::Str ip, uint16_t port) const;

    void add_url_seed(int64_t handle_id, rust::Str url) const;

    TorrentStatusInfo torrent_status(int64_t handle_id) const;

    rust::Vec<uint8_t> export_torrent_bytes(int64_t handle_id) const;

    rust::Vec<rust::String> dht_get_peers_blocking(rust::Str infohash_hex,
                                                   uint32_t timeout_ms) const;

    void add_dht_node(rust::Str host, uint16_t port) const;

    void dht_announce(rust::Str infohash_hex, uint16_t port, bool is_seed) const;

    DhtScrapeResult dht_scrape_bep33_blocking(rust::Str infohash_hex,
                                              rust::Slice<const rust::String> extra_nodes,
                                              uint32_t timeout_ms) const;

    uint32_t dht_put_mutable_bep44(rust::Slice<const uint8_t> public_key,
                                   rust::Str salt,
                                   int64_t seq,
                                   rust::Slice<const uint8_t> bencoded_value,
                                   rust::Slice<const uint8_t> signature,
                                   uint32_t timeout_ms) const;

    DhtMutableItem dht_get_mutable_bep44(rust::Slice<const uint8_t> public_key,
                                         rust::Str salt,
                                         uint32_t timeout_ms) const;

private:
    struct Impl;
    std::unique_ptr<Impl> impl_;
};

std::unique_ptr<BridgeSession> create_session(const SessionConfig& cfg);

CreatedTorrent create_torrent_from_path(const CreateTorrentOptions& opts);

rust::String libtorrent_version();

}  // namespace libtorrent_bridge
