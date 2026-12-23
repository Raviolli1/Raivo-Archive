#include "bridge.hpp"
#include "libtorrent-bridge/src/ffi.rs.h"

#include <algorithm>
#include <array>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <filesystem>
#include <iomanip>
#include <map>
#include <memory>
#include <set>
#include <sstream>
#include <stdexcept>
#include <thread>
#include <type_traits>
#include <utility>

#include <boost/asio/ip/address.hpp>
#include <libtorrent/add_torrent_params.hpp>
#include <libtorrent/alert_types.hpp>
#include <libtorrent/bdecode.hpp>
#include <libtorrent/bencode.hpp>
#include <libtorrent/create_torrent.hpp>
#include <libtorrent/download_priority.hpp>
#include <libtorrent/entry.hpp>
#include <libtorrent/file_storage.hpp>
#include <libtorrent/kademlia/announce_flags.hpp>
#include <libtorrent/load_torrent.hpp>
#include <libtorrent/magnet_uri.hpp>
#include <libtorrent/session.hpp>
#include <libtorrent/session_params.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/sha1_hash.hpp>
#include <libtorrent/torrent_flags.hpp>
#include <libtorrent/torrent_handle.hpp>
#include <libtorrent/torrent_info.hpp>
#include <libtorrent/torrent_status.hpp>
#include <libtorrent/version.hpp>
#include <libtorrent/write_resume_data.hpp>

namespace libtorrent_bridge {

namespace {

// Self-contained hex codecs so we never depend on libtorrent::aux::to_hex/from_hex,
// which are internal symbols hidden in macOS/Homebrew dylib builds.
std::string bytes_to_hex(const char* data, size_t len) {
    static constexpr char kHex[] = "0123456789abcdef";
    std::string out;
    out.reserve(len * 2);
    for (size_t i = 0; i < len; ++i) {
        const auto byte = static_cast<unsigned char>(data[i]);
        out.push_back(kHex[byte >> 4]);
        out.push_back(kHex[byte & 0x0f]);
    }
    return out;
}

int hex_nibble(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

bool hex_to_bytes(const std::string& hex, char* out, size_t out_len) {
    if (hex.size() != out_len * 2) {
        return false;
    }
    for (size_t i = 0; i < out_len; ++i) {
        int hi = hex_nibble(hex[i * 2]);
        int lo = hex_nibble(hex[i * 2 + 1]);
        if (hi < 0 || lo < 0) {
            return false;
        }
        out[i] = static_cast<char>((hi << 4) | lo);
    }
    return true;
}

std::string to_hex_v1(const lt::info_hash_t& ih) {
    if (!ih.has_v1()) {
        return {};
    }
    return bytes_to_hex(ih.v1.data(), ih.v1.size());
}

std::string to_hex_v2(const lt::info_hash_t& ih) {
    if (!ih.has_v2()) {
        return {};
    }
    return bytes_to_hex(ih.v2.data(), ih.v2.size());
}

/// Parses a 40-char hex SHA-1 infohash or a 64-char hex SHA-256 v2 infohash
/// (optionally prefixed with `btmh:1220` / `urn:btmh:1220`), truncating v2
/// hashes to their first 20 bytes per BEP 52 DHT lookup rules.
lt::sha1_hash parse_dht_target_hash(const std::string& raw_hex) {
    std::string hex_str = raw_hex;
    const std::string p1 = "urn:btmh:1220";
    const std::string p2 = "btmh:1220";
    if (hex_str.rfind(p1, 0) == 0) {
        hex_str = hex_str.substr(p1.size());
    } else if (hex_str.rfind(p2, 0) == 0) {
        hex_str = hex_str.substr(p2.size());
    }
    if (hex_str.size() == 64) {
        hex_str = hex_str.substr(0, 40);
    }
    if (hex_str.size() != 40) {
        throw std::invalid_argument("expected 40-char (v1) or 64-char (v2) hex infohash");
    }
    lt::sha1_hash out;
    if (!hex_to_bytes(hex_str, out.data(), out.size())) {
        throw std::invalid_argument("invalid hexadecimal characters in infohash");
    }
    return out;
}

bool try_parse_udp_endpoint(const std::string& host_port, lt::udp::endpoint& out) {
    if (host_port.empty()) {
        return false;
    }
    std::string host;
    std::string port_str;
    if (host_port.front() == '[') {
        auto rb = host_port.find(']');
        if (rb == std::string::npos || rb + 2 > host_port.size() || host_port[rb + 1] != ':') {
            return false;
        }
        host = host_port.substr(1, rb - 1);
        port_str = host_port.substr(rb + 2);
    } else {
        auto colon = host_port.rfind(':');
        if (colon == std::string::npos) {
            return false;
        }
        host = host_port.substr(0, colon);
        port_str = host_port.substr(colon + 1);
    }
    boost::system::error_code ec;
    auto addr = boost::asio::ip::make_address(host, ec);
    if (ec) {
        return false;
    }
    unsigned long port_val = 0;
    try {
        port_val = std::stoul(port_str);
    } catch (...) {
        return false;
    }
    if (port_val == 0 || port_val > 65535) {
        return false;
    }
    out = lt::udp::endpoint(addr, static_cast<uint16_t>(port_val));
    return true;
}

lt::download_priority_t to_priority(uint8_t p) {
    if (p > 7) {
        p = 7;
    }
    return lt::download_priority_t(p);
}

std::string mutable_cache_key(const std::array<char, 32>& pk, const std::string& salt) {
    return bytes_to_hex(pk.data(), pk.size()) + ":" + salt;
}

std::string endpoint_key(const lt::udp::endpoint& ep) {
    return ep.address().to_string() + ":" + std::to_string(ep.port());
}

std::string ascii_lower(std::string s) {
    for (char& c : s) {
        if (c >= 'A' && c <= 'Z') {
            c = static_cast<char>(c - 'A' + 'a');
        }
    }
    return s;
}

bool is_i2p_url(const std::string& url) {
    if (url.empty()) {
        return false;
    }
    for (unsigned char c : url) {
        if (c <= 0x20 || c == 0x7f || c == '\\') {
            return false;
        }
    }
    auto scheme_end = url.find("://");
    if (scheme_end == std::string::npos) {
        return false;
    }
    std::string scheme = ascii_lower(url.substr(0, scheme_end));
    if (scheme != "http" && scheme != "https" && scheme != "udp") {
        return false;
    }
    std::string rest = url.substr(scheme_end + 3);
    auto auth_end = rest.find_first_of("/?#");
    std::string authority = auth_end == std::string::npos ? rest : rest.substr(0, auth_end);
    auto at_pos = authority.rfind('@');
    if (at_pos != std::string::npos) {
        authority = authority.substr(at_pos + 1);
    }
    if (authority.empty() || authority.front() == '[') {
        return false;
    }
    auto colon_pos = authority.rfind(':');
    std::string host = colon_pos == std::string::npos ? authority : authority.substr(0, colon_pos);
    host = ascii_lower(std::move(host));
    while (!host.empty() && host.back() == '.') {
        host.pop_back();
    }
    return host.size() > 4 && host.compare(host.size() - 4, 4, ".i2p") == 0;
}

// libtorrent 2.1+ (e.g. modern vcpkg ports on Windows) removed BEP 17 `http_seeds` /
// `remove_http_seed`. Detect them via C++17 SFINAE so libtorrent 2.0.x builds still strip
// legacy BEP 17 HTTP seeds while libtorrent 2.1+ builds compile cleanly.
template <typename T, typename = void>
struct has_atp_http_seeds : std::false_type {};

template <typename T>
struct has_atp_http_seeds<T, std::void_t<decltype(std::declval<T&>().http_seeds.clear())>>
    : std::true_type {};

template <typename T, typename = void>
struct has_handle_http_seeds : std::false_type {};

template <typename T>
struct has_handle_http_seeds<
    T,
    std::void_t<
        decltype(std::declval<const T&>().http_seeds()),
        decltype(std::declval<T&>().remove_http_seed(std::declval<const std::string&>()))>>
    : std::true_type {};

template <typename Atp>
void clear_http_seeds_if_supported(Atp& atp) {
    if constexpr (has_atp_http_seeds<Atp>::value) {
        atp.http_seeds.clear();
    } else {
        (void)atp;
    }
}

template <typename Handle>
void remove_http_seeds_if_supported(Handle& h) {
    if constexpr (has_handle_http_seeds<Handle>::value) {
        for (const auto& url : h.http_seeds()) {
            h.remove_http_seed(url);
        }
    } else {
        (void)h;
    }
}

struct NoHttpSeedsStub {};
static_assert(!has_atp_http_seeds<NoHttpSeedsStub>::value);
static_assert(!has_handle_http_seeds<NoHttpSeedsStub>::value);

void sanitize_atp_for_i2p(lt::add_torrent_params& atp) {
    atp.flags |= lt::torrent_flags::i2p_torrent;

    std::vector<std::string> kept_trackers;
    std::vector<int> kept_tiers;
    for (size_t i = 0; i < atp.trackers.size(); ++i) {
        if (is_i2p_url(atp.trackers[i])) {
            kept_trackers.push_back(atp.trackers[i]);
            kept_tiers.push_back(i < atp.tracker_tiers.size() ? atp.tracker_tiers[i] : 0);
        }
    }
    atp.trackers = std::move(kept_trackers);
    atp.tracker_tiers = std::move(kept_tiers);
    atp.url_seeds.clear();
    clear_http_seeds_if_supported(atp);
    atp.peers.clear();
    atp.dht_nodes.clear();
}

void strip_clearnet_from_handle(lt::torrent_handle& h) {
    std::vector<lt::announce_entry> kept_trackers;
    bool changed_trackers = false;
    for (const auto& tr : h.trackers()) {
        if (is_i2p_url(tr.url)) {
            kept_trackers.push_back(tr);
        } else {
            changed_trackers = true;
        }
    }
    if (changed_trackers) {
        h.replace_trackers(kept_trackers);
    }
    for (const auto& url : h.url_seeds()) {
        h.remove_url_seed(url);
    }
    remove_http_seeds_if_supported(h);
}

}  // namespace

struct PieceCacheKey {
    int64_t handle_id;
    uint32_t piece_index;

    bool operator<(const PieceCacheKey& other) const {
        if (handle_id != other.handle_id) {
            return handle_id < other.handle_id;
        }
        return piece_index < other.piece_index;
    }
};

struct CachedPiece {
    std::vector<uint8_t> data;
    std::string error;
};

struct CachedMutableItem {
    bool found = false;
    bool authoritative = false;
    std::array<char, 32> key{};
    std::array<char, 64> signature{};
    int64_t seq = 0;
    std::string salt;
    std::vector<uint8_t> bencoded_value;
};

struct DirectScrapeReply {
    bool done = false;
    bool responded = false;
    bool has_bfsd = false;
    std::array<uint8_t, 256> bfsd{};
    bool has_bfpe = false;
    std::array<uint8_t, 256> bfpe{};
    std::vector<std::string> compact_peers;
    std::vector<lt::udp::endpoint> closer_nodes;
};

struct PieceWaiter {
    bool ready = false;
    CachedPiece result;
};

struct DhtPeersWaiter {
    std::vector<std::string> peers;
};

struct DhtMutableWaiter {
    bool has_value = false;
    CachedMutableItem best;
};

struct DhtPutWaiter {
    int64_t expected_seq = 0;
    bool done = false;
    uint32_t num_success = 0;
};

struct LiveNodesWaiter {
    bool ready = false;
    std::vector<lt::udp::endpoint> nodes;
};

template <typename F>
struct ScopeExit {
    F fn;
    bool active = true;
    explicit ScopeExit(F f) : fn(std::move(f)) {}
    ~ScopeExit() {
        if (active) {
            fn();
        }
    }
    ScopeExit(const ScopeExit&) = delete;
    ScopeExit& operator=(const ScopeExit&) = delete;
};

template <typename F>
ScopeExit<F> make_scope_exit(F f) {
    return ScopeExit<F>(std::move(f));
}

template <typename Vec, typename Ptr>
void erase_waiter_from_vec(Vec& vec, const Ptr& target) {
    auto it = std::find(vec.begin(), vec.end(), target);
    if (it != vec.end()) {
        vec.erase(it);
    }
}

template <typename Map, typename Key, typename Ptr>
void erase_waiter_from_map(Map& map, const Key& key, const Ptr& target) {
    auto it = map.find(key);
    if (it == map.end()) {
        return;
    }
    erase_waiter_from_vec(it->second, target);
    if (it->second.empty()) {
        map.erase(it);
    }
}

struct BridgeSession::Impl {
    std::unique_ptr<lt::session> session;
    bool i2p_only = false;
    bool proxied = false;
    bool has_outgoing_interface = false;
    mutable std::mutex mutex;
    mutable std::condition_variable cv;
    mutable bool alert_poller_active = false;
    mutable int64_t next_id = 1;
    mutable std::unordered_map<int64_t, lt::torrent_handle> handles;
    mutable std::map<PieceCacheKey, std::vector<std::shared_ptr<PieceWaiter>>> piece_waiters;
    mutable std::unordered_map<std::string, std::vector<std::shared_ptr<DhtPeersWaiter>>>
        dht_peers_waiters;
    mutable std::unordered_map<std::string, std::vector<std::shared_ptr<DhtMutableWaiter>>>
        dht_mutable_waiters;
    mutable std::unordered_map<std::string, std::vector<std::shared_ptr<DhtPutWaiter>>>
        dht_put_waiters;
    mutable std::vector<std::shared_ptr<LiveNodesWaiter>> live_nodes_waiters;
    mutable std::unordered_map<uint64_t, std::shared_ptr<DirectScrapeReply>> direct_waiters;
    mutable std::vector<std::string> i2p_errors;
    mutable std::vector<lt::sha1_hash> local_dht_nids;
    mutable uint64_t next_direct_req_id = 1;

    lt::torrent_handle lookup_locked(int64_t handle_id) const {
        auto it = handles.find(handle_id);
        if (it == handles.end()) {
            throw std::runtime_error("unknown torrent handle_id: " + std::to_string(handle_id));
        }
        if (!it->second.is_valid()) {
            throw std::runtime_error("invalid torrent handle for id: " + std::to_string(handle_id));
        }
        return it->second;
    }

    int64_t find_handle_id_locked(const lt::torrent_handle& h) const {
        for (const auto& kv : handles) {
            if (kv.second == h) {
                return kv.first;
            }
        }
        return -1;
    }

    void drain_alerts_locked() const {
        std::vector<lt::alert*> alerts;
        session->pop_alerts(&alerts);
        bool woke_any = false;
        for (lt::alert* a : alerts) {
            if (auto* rp = lt::alert_cast<lt::read_piece_alert>(a)) {
                int64_t hid = find_handle_id_locked(rp->handle);
                if (hid < 0) {
                    continue;
                }
                PieceCacheKey key{hid, static_cast<uint32_t>(static_cast<int>(rp->piece))};
                auto wit = piece_waiters.find(key);
                if (wit == piece_waiters.end()) {
                    continue;
                }
                CachedPiece cp;
                if (rp->error) {
                    cp.error = rp->error.message();
                } else if (rp->buffer && rp->size >= 0) {
                    cp.data.assign(
                        reinterpret_cast<const uint8_t*>(rp->buffer.get()),
                        reinterpret_cast<const uint8_t*>(rp->buffer.get()) + rp->size);
                }
                auto waiters = std::move(wit->second);
                piece_waiters.erase(wit);
                for (size_t i = 0; i < waiters.size(); ++i) {
                    waiters[i]->result = (i + 1 == waiters.size()) ? std::move(cp) : cp;
                    waiters[i]->ready = true;
                }
                woke_any = true;
            } else if (auto* dp = lt::alert_cast<lt::dht_get_peers_reply_alert>(a)) {
                std::string ih_hex = bytes_to_hex(dp->info_hash.data(), dp->info_hash.size());
                auto wit = dht_peers_waiters.find(ih_hex);
                if (wit == dht_peers_waiters.end()) {
                    continue;
                }
                const auto peers = dp->peers();
                if (peers.empty()) {
                    continue;
                }
                for (auto& w : wit->second) {
                    for (const auto& ep : peers) {
                        if (w->peers.size() >= 512) {
                            break;
                        }
                        w->peers.push_back(ep.address().to_string() + ":" + std::to_string(ep.port()));
                    }
                }
                woke_any = true;
            } else if (auto* dm = lt::alert_cast<lt::dht_mutable_item_alert>(a)) {
                std::string k = mutable_cache_key(dm->key, dm->salt);
                auto wit = dht_mutable_waiters.find(k);
                if (wit == dht_mutable_waiters.end()) {
                    continue;
                }
                CachedMutableItem item;
                item.authoritative = dm->authoritative;
                item.key = dm->key;
                item.signature = dm->signature;
                item.seq = dm->seq;
                item.salt = dm->salt;
                if (dm->item.type() != lt::entry::undefined_t) {
                    std::vector<char> enc;
                    lt::bencode(std::back_inserter(enc), dm->item);
                    item.bencoded_value.assign(
                        reinterpret_cast<const uint8_t*>(enc.data()),
                        reinterpret_cast<const uint8_t*>(enc.data()) + enc.size());
                    item.found = true;
                }
                for (auto& w : wit->second) {
                    if (!w->has_value || item.authoritative ||
                        (item.found && (!w->best.found || item.seq >= w->best.seq))) {
                        w->best = item;
                        w->has_value = true;
                    }
                }
                woke_any = true;
            } else if (auto* dput = lt::alert_cast<lt::dht_put_alert>(a)) {
                std::string k = mutable_cache_key(dput->public_key, dput->salt);
                auto wit = dht_put_waiters.find(k);
                if (wit == dht_put_waiters.end()) {
                    continue;
                }
                uint32_t successes = static_cast<uint32_t>(std::max(0, dput->num_success));
                for (auto& w : wit->second) {
                    if (w->expected_seq == dput->seq) {
                        w->num_success = successes;
                        w->done = true;
                        woke_any = true;
                    }
                }
            } else if (auto* ia = lt::alert_cast<lt::i2p_alert>(a)) {
                if (i2p_errors.size() < 1024) {
                    i2p_errors.push_back(ia->error.message());
                }
            } else if (auto* dsa = lt::alert_cast<lt::dht_stats_alert>(a)) {
                if (!dsa->nid.is_all_zeros() && local_dht_nids.size() < 16 &&
                    std::find(local_dht_nids.begin(), local_dht_nids.end(), dsa->nid) ==
                        local_dht_nids.end()) {
                    local_dht_nids.push_back(dsa->nid);
                    woke_any = true;
                }
            } else if (auto* dlna = lt::alert_cast<lt::dht_live_nodes_alert>(a)) {
                if (live_nodes_waiters.empty()) {
                    continue;
                }
                auto waiters = std::move(live_nodes_waiters);
                live_nodes_waiters.clear();
                const auto nodes = dlna->nodes();
                for (auto& w : waiters) {
                    for (const auto& pair : nodes) {
                        w->nodes.push_back(pair.second);
                    }
                    w->ready = true;
                }
                woke_any = true;
            } else if (auto* ddra = lt::alert_cast<lt::dht_direct_response_alert>(a)) {
                uint64_t req_id = static_cast<uint64_t>(
                    reinterpret_cast<uintptr_t>(ddra->userdata.get<uint64_t>()));
                auto wit = direct_waiters.find(req_id);
                if (wit == direct_waiters.end()) {
                    continue;
                }
                std::shared_ptr<DirectScrapeReply> rep = std::move(wit->second);
                direct_waiters.erase(wit);
                rep->done = true;
                lt::bdecode_node root = ddra->response();
                if (root.type() == lt::bdecode_node::dict_t) {
                    rep->responded = true;
                    lt::bdecode_node r = root.dict_find_dict("r");
                    if (r.type() == lt::bdecode_node::dict_t) {
                        auto bfsd = r.dict_find_string_value("BFsd");
                        if (bfsd.size() == 256) {
                            rep->has_bfsd = true;
                            for (size_t i = 0; i < 256; ++i) {
                                rep->bfsd[i] = static_cast<uint8_t>(bfsd[i]);
                            }
                        }
                        auto bfpe = r.dict_find_string_value("BFpe");
                        if (bfpe.size() == 256) {
                            rep->has_bfpe = true;
                            for (size_t i = 0; i < 256; ++i) {
                                rep->bfpe[i] = static_cast<uint8_t>(bfpe[i]);
                            }
                        }
                        lt::bdecode_node values = r.dict_find_list("values");
                        if (values.type() == lt::bdecode_node::list_t) {
                            for (int i = 0; i < values.list_size(); ++i) {
                                auto item = values.list_string_value_at(i);
                                if (!item.empty()) {
                                    rep->compact_peers.emplace_back(item.data(), item.size());
                                }
                            }
                        }
                        auto nodes = r.dict_find_string_value("nodes");
                        if (nodes.size() >= 26 && (nodes.size() % 26) == 0) {
                            for (size_t off = 0; off + 26 <= nodes.size(); off += 26) {
                                std::array<unsigned char, 4> ip_bytes{
                                    static_cast<unsigned char>(nodes[off + 20]),
                                    static_cast<unsigned char>(nodes[off + 21]),
                                    static_cast<unsigned char>(nodes[off + 22]),
                                    static_cast<unsigned char>(nodes[off + 23]),
                                };
                                uint16_t port = static_cast<uint16_t>(
                                    (static_cast<uint16_t>(static_cast<unsigned char>(nodes[off + 24])) << 8) |
                                    static_cast<uint16_t>(static_cast<unsigned char>(nodes[off + 25])));
                                if (port > 0) {
                                    boost::asio::ip::address_v4 addr(ip_bytes);
                                    rep->closer_nodes.emplace_back(addr, port);
                                }
                            }
                        }
                    }
                }
                woke_any = true;
            }
        }
        if (woke_any) {
            cv.notify_all();
        }
    }

    template <typename Pred>
    bool wait_until_locked(std::unique_lock<std::mutex>& lock,
                           std::chrono::steady_clock::time_point deadline,
                           Pred&& pred) const {
        while (true) {
            drain_alerts_locked();
            if (pred()) {
                return true;
            }
            auto now = std::chrono::steady_clock::now();
            if (now >= deadline) {
                return false;
            }
            auto remaining_ms = std::chrono::duration_cast<std::chrono::milliseconds>(deadline - now).count();
            auto slice_ms = std::max<int64_t>(1, std::min<int64_t>(25, remaining_ms));
            if (!alert_poller_active) {
                alert_poller_active = true;
                lock.unlock();
                try {
                    session->wait_for_alert(lt::milliseconds(slice_ms));
                } catch (...) {
                    lock.lock();
                    alert_poller_active = false;
                    cv.notify_all();
                    throw;
                }
                lock.lock();
                alert_poller_active = false;
                drain_alerts_locked();
                cv.notify_all();
                if (pred()) {
                    return true;
                }
            } else {
                auto wake_at = std::min(deadline, now + std::chrono::milliseconds(slice_ms));
                cv.wait_until(lock, wake_at, [&]() { return pred() || !alert_poller_active; });
                if (pred()) {
                    return true;
                }
            }
        }
    }
};

BridgeSession::BridgeSession(const SessionConfig& cfg) : impl_(std::make_unique<Impl>()) {
    lt::settings_pack sp;
    sp.set_str(lt::settings_pack::listen_interfaces, std::string(cfg.listen_interfaces));
    if (!cfg.outgoing_interfaces.empty()) {
        sp.set_str(lt::settings_pack::outgoing_interfaces, std::string(cfg.outgoing_interfaces));
    }
    sp.set_bool(lt::settings_pack::enable_dht, cfg.enable_dht);
    if (cfg.dht_loopback_mode) {
        sp.set_str(lt::settings_pack::dht_bootstrap_nodes, std::string(cfg.dht_bootstrap_nodes));
        sp.set_bool(lt::settings_pack::dht_restrict_routing_ips, false);
        sp.set_bool(lt::settings_pack::dht_restrict_search_ips, false);
        sp.set_bool(lt::settings_pack::dht_ignore_dark_internet, false);
    } else if (!cfg.dht_bootstrap_nodes.empty()) {
        sp.set_str(lt::settings_pack::dht_bootstrap_nodes, std::string(cfg.dht_bootstrap_nodes));
    }
    sp.set_bool(lt::settings_pack::enable_lsd, cfg.enable_lsd);
    sp.set_bool(lt::settings_pack::enable_upnp, cfg.enable_upnp);
    sp.set_bool(lt::settings_pack::enable_natpmp, cfg.enable_natpmp);
    sp.set_bool(lt::settings_pack::anonymous_mode, cfg.anonymous_mode);
    sp.set_bool(lt::settings_pack::allow_multiple_connections_per_ip,
                cfg.allow_multiple_connections_per_ip);
    // Keep warm peer connections open between on-demand VFS/slicer piece ranges
    // instead of immediately disconnecting when total_wanted temporarily equals total_wanted_done.
    sp.set_bool(lt::settings_pack::close_redundant_connections, false);
    sp.set_int(lt::settings_pack::min_reconnect_time, 1);
    sp.set_int(lt::settings_pack::download_rate_limit, cfg.download_rate_limit);
    sp.set_int(lt::settings_pack::upload_rate_limit, cfg.upload_rate_limit);

    if (!cfg.user_agent.empty()) {
        sp.set_str(lt::settings_pack::user_agent, std::string(cfg.user_agent));
    }

    // Privacy proxy settings (SOCKS5 / HTTP)
    if (cfg.proxy_type != 0 && !cfg.proxy_hostname.empty()) {
        int lt_proxy = lt::settings_pack::none;
        switch (cfg.proxy_type) {
            case 1:
                lt_proxy = lt::settings_pack::socks5;
                break;
            case 2:
                lt_proxy = lt::settings_pack::socks5_pw;
                break;
            case 3:
                lt_proxy = lt::settings_pack::http;
                break;
            case 4:
                lt_proxy = lt::settings_pack::http_pw;
                break;
            default:
                throw std::invalid_argument("unsupported proxy_type value");
        }
        sp.set_int(lt::settings_pack::proxy_type, lt_proxy);
        sp.set_str(lt::settings_pack::proxy_hostname, std::string(cfg.proxy_hostname));
        sp.set_int(lt::settings_pack::proxy_port, static_cast<int>(cfg.proxy_port));
        if (!cfg.proxy_username.empty()) {
            sp.set_str(lt::settings_pack::proxy_username, std::string(cfg.proxy_username));
            sp.set_str(lt::settings_pack::proxy_password, std::string(cfg.proxy_password));
        }
        sp.set_bool(lt::settings_pack::proxy_hostnames, cfg.proxy_hostnames);
        sp.set_bool(lt::settings_pack::proxy_peer_connections, cfg.proxy_peer_connections);
        sp.set_bool(lt::settings_pack::proxy_tracker_connections, cfg.proxy_tracker_connections);
    }

    impl_->proxied = (cfg.proxy_type != 0 && !cfg.proxy_hostname.empty());
    impl_->has_outgoing_interface = !cfg.outgoing_interfaces.empty();
    impl_->i2p_only = !cfg.i2p_hostname.empty();

    if (impl_->i2p_only) {
        sp.set_str(lt::settings_pack::listen_interfaces, "127.0.0.1:0");
        sp.set_bool(lt::settings_pack::enable_dht, false);
        sp.set_bool(lt::settings_pack::enable_lsd, false);
        sp.set_bool(lt::settings_pack::enable_upnp, false);
        sp.set_bool(lt::settings_pack::enable_natpmp, false);
        sp.set_bool(lt::settings_pack::anonymous_mode, true);
        sp.set_str(lt::settings_pack::dht_bootstrap_nodes, "");
        sp.set_str(lt::settings_pack::user_agent, "");
        sp.set_str(lt::settings_pack::i2p_hostname, std::string(cfg.i2p_hostname));
        sp.set_int(lt::settings_pack::i2p_port, cfg.i2p_port);
        sp.set_bool(lt::settings_pack::allow_i2p_mixed, false);
        if (cfg.i2p_inbound_quantity > 0) {
            sp.set_int(lt::settings_pack::i2p_inbound_quantity, cfg.i2p_inbound_quantity);
        }
        if (cfg.i2p_outbound_quantity > 0) {
            sp.set_int(lt::settings_pack::i2p_outbound_quantity, cfg.i2p_outbound_quantity);
        }
        if (cfg.i2p_inbound_length > 0) {
            sp.set_int(lt::settings_pack::i2p_inbound_length, cfg.i2p_inbound_length);
        }
        if (cfg.i2p_outbound_length > 0) {
            sp.set_int(lt::settings_pack::i2p_outbound_length, cfg.i2p_outbound_length);
        }
    }

    sp.set_int(lt::settings_pack::alert_queue_size, 4096);
    lt::alert_category_t mask = lt::alert_category::error | lt::alert_category::storage;
    if (!impl_->i2p_only) {
        mask |= lt::alert_category::dht | lt::alert_category::dht_operation;
    }
    sp.set_int(lt::settings_pack::alert_mask, static_cast<int>(static_cast<uint32_t>(mask)));

    lt::session_params params(std::move(sp));
    impl_->session = std::make_unique<lt::session>(std::move(params));
}

BridgeSession::~BridgeSession() = default;

uint16_t BridgeSession::listen_port() const {
    return impl_->session->listen_port();
}

void BridgeSession::pause_session() const {
    impl_->session->pause();
}

void BridgeSession::resume_session() const {
    impl_->session->resume();
}

bool BridgeSession::is_session_paused() const {
    return impl_->session->is_paused();
}

bool BridgeSession::is_i2p_only() const noexcept {
    return impl_->i2p_only;
}

bool BridgeSession::is_proxied() const noexcept {
    return impl_->proxied;
}

bool BridgeSession::has_outgoing_interface() const noexcept {
    return impl_->has_outgoing_interface;
}

bool BridgeSession::torrent_is_i2p(int64_t handle_id) const {
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
    }
    return (h.flags() & lt::torrent_flags::i2p_torrent) != lt::torrent_flags_t{};
}

rust::Vec<rust::String> BridgeSession::pop_i2p_errors() const {
    std::lock_guard<std::mutex> lock(impl_->mutex);
    impl_->drain_alerts_locked();
    rust::Vec<rust::String> out;
    for (const auto& err : impl_->i2p_errors) {
        out.push_back(rust::String::lossy(err));
    }
    impl_->i2p_errors.clear();
    return out;
}

int64_t BridgeSession::add_torrent_bytes(rust::Slice<const uint8_t> torrent_bytes,
                                         const AddTorrentOptions& opts) const {
    lt::span<const char> raw(reinterpret_cast<const char*>(torrent_bytes.data()),
                             static_cast<std::ptrdiff_t>(torrent_bytes.size()));
    lt::add_torrent_params atp;
    try {
        atp = lt::load_torrent_buffer(raw);
    } catch (const std::exception& e) {
        throw std::runtime_error(std::string("failed to parse torrent bytes: ") + e.what());
    }
    if (!atp.ti) {
        throw std::runtime_error("failed to parse torrent bytes: missing torrent_info");
    }

    atp.save_path = std::string(opts.save_path);
    atp.flags &= ~lt::torrent_flags::auto_managed;

    if (opts.seed_mode) {
        atp.flags |= lt::torrent_flags::seed_mode;
    }
    if (impl_->i2p_only) {
        sanitize_atp_for_i2p(atp);
        // Always add paused first so clearnet trackers/webseeds embedded in `atp.ti`
        // are stripped before the torrent can initiate any network announcement.
        atp.flags |= lt::torrent_flags::paused;
    } else if (opts.paused) {
        atp.flags |= lt::torrent_flags::paused;
    } else {
        atp.flags &= ~lt::torrent_flags::paused;
    }
    if (opts.default_dont_download) {
        atp.piece_priorities.assign(static_cast<size_t>(atp.ti->num_pieces()), lt::dont_download);
    }

    lt::error_code ec;
    lt::torrent_handle h = impl_->session->add_torrent(std::move(atp), ec);
    if (ec) {
        throw std::runtime_error("failed to add torrent: " + ec.message());
    }

    if (impl_->i2p_only) {
        strip_clearnet_from_handle(h);
        if (!opts.paused) {
            h.resume();
        }
    }

    std::lock_guard<std::mutex> lock(impl_->mutex);
    int64_t id = impl_->next_id++;
    impl_->handles.emplace(id, std::move(h));
    return id;
}

int64_t BridgeSession::add_magnet_uri(rust::Str magnet_uri,
                                      const AddTorrentOptions& opts) const {
    lt::error_code ec;
    lt::add_torrent_params atp = lt::parse_magnet_uri(std::string(magnet_uri), ec);
    if (ec) {
        throw std::runtime_error("failed to parse magnet URI: " + ec.message());
    }
    atp.save_path = std::string(opts.save_path);
    atp.flags &= ~lt::torrent_flags::auto_managed;
    if (impl_->i2p_only) {
        sanitize_atp_for_i2p(atp);
        atp.flags |= lt::torrent_flags::paused;
    } else if (opts.paused) {
        atp.flags |= lt::torrent_flags::paused;
    } else {
        atp.flags &= ~lt::torrent_flags::paused;
    }
    if (opts.default_dont_download) {
        atp.flags |= lt::torrent_flags::default_dont_download;
    }

    lt::torrent_handle h = impl_->session->add_torrent(std::move(atp), ec);
    if (ec) {
        throw std::runtime_error("failed to add magnet torrent: " + ec.message());
    }

    if (impl_->i2p_only) {
        strip_clearnet_from_handle(h);
        if (!opts.paused) {
            h.resume();
        }
    }

    std::lock_guard<std::mutex> lock(impl_->mutex);
    int64_t id = impl_->next_id++;
    impl_->handles.emplace(id, std::move(h));
    return id;
}

void BridgeSession::remove_torrent(int64_t handle_id, bool delete_files) const {
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
        impl_->handles.erase(handle_id);
        bool woke_any = false;
        for (auto it = impl_->piece_waiters.begin(); it != impl_->piece_waiters.end();) {
            if (it->first.handle_id == handle_id) {
                for (auto& w : it->second) {
                    w->result.error = "torrent removed";
                    w->ready = true;
                }
                it = impl_->piece_waiters.erase(it);
                woke_any = true;
            } else {
                ++it;
            }
        }
        if (woke_any) {
            impl_->cv.notify_all();
        }
    }
    lt::remove_flags_t flags = delete_files ? lt::session::delete_files : lt::remove_flags_t{};
    impl_->session->remove_torrent(h, flags);
}

void BridgeSession::pause_torrent(int64_t handle_id) const {
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
    }
    h.unset_flags(lt::torrent_flags::auto_managed);
    h.pause();
}

void BridgeSession::resume_torrent(int64_t handle_id) const {
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
    }
    h.resume();
}

void BridgeSession::set_all_piece_priorities(int64_t handle_id, uint8_t priority) const {
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
    }
    auto ti = h.torrent_file();
    if (!ti) {
        throw std::runtime_error("cannot set piece priorities before metadata is available");
    }
    std::vector<lt::download_priority_t> prios(static_cast<size_t>(ti->num_pieces()),
                                               to_priority(priority));
    h.prioritize_pieces(prios);
}

void BridgeSession::prioritize_piece_range(int64_t handle_id,
                                           uint32_t start_piece,
                                           uint32_t end_piece,
                                           uint8_t priority) const {
    if (end_piece < start_piece) {
        throw std::invalid_argument("end_piece must be >= start_piece");
    }
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
    }
    auto ti = h.torrent_file();
    if (!ti) {
        throw std::runtime_error("cannot prioritize piece range before metadata is available");
    }
    if (end_piece >= static_cast<uint32_t>(ti->num_pieces())) {
        throw std::out_of_range("piece range exceeds torrent piece count");
    }
    auto prio = to_priority(priority);
    std::vector<std::pair<lt::piece_index_t, lt::download_priority_t>> updates;
    updates.reserve(end_piece - start_piece + 1);
    for (uint32_t p = start_piece; p <= end_piece; ++p) {
        updates.emplace_back(lt::piece_index_t(static_cast<int>(p)), prio);
    }
    h.prioritize_pieces(updates);
}

bool BridgeSession::have_piece(int64_t handle_id, uint32_t piece_index) const {
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
    }
    return h.have_piece(lt::piece_index_t(static_cast<int>(piece_index)));
}

bool BridgeSession::have_piece_range(int64_t handle_id,
                                     uint32_t start_piece,
                                     uint32_t end_piece) const {
    if (end_piece < start_piece) {
        return false;
    }
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
    }
    for (uint32_t p = start_piece; p <= end_piece; ++p) {
        if (!h.have_piece(lt::piece_index_t(static_cast<int>(p)))) {
            return false;
        }
    }
    return true;
}

rust::Vec<uint8_t> BridgeSession::read_piece_blocking(int64_t handle_id,
                                                      uint32_t piece_index,
                                                      uint32_t timeout_ms) const {
    lt::torrent_handle h;
    PieceCacheKey key{handle_id, piece_index};
    auto waiter = std::make_shared<PieceWaiter>();
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
        impl_->piece_waiters[key].push_back(waiter);
    }
    auto cleanup = make_scope_exit([&]() {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        erase_waiter_from_map(impl_->piece_waiters, key, waiter);
    });

    h.read_piece(lt::piece_index_t(static_cast<int>(piece_index)));

    auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(timeout_ms);
    std::unique_lock<std::mutex> lock(impl_->mutex);
    bool got = impl_->wait_until_locked(lock, deadline, [&]() { return waiter->ready; });
    lock.unlock();
    if (!got) {
        throw std::runtime_error("timed out waiting for read_piece alert on piece " +
                                 std::to_string(piece_index));
    }
    if (!waiter->result.error.empty()) {
        throw std::runtime_error("read_piece failed for piece " +
                                 std::to_string(piece_index) + ": " + waiter->result.error);
    }
    rust::Vec<uint8_t> out;
    out.reserve(waiter->result.data.size());
    for (uint8_t b : waiter->result.data) {
        out.push_back(b);
    }
    return out;
}

void BridgeSession::connect_peer(int64_t handle_id, rust::Str ip, uint16_t port) const {
    if (impl_->i2p_only) {
        throw std::runtime_error(
            "refusing clearnet IP connect_peer while I2P-only isolation is active");
    }
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
    }
    boost::system::error_code ec;
    auto addr = boost::asio::ip::make_address(std::string(ip), ec);
    if (ec) {
        throw std::invalid_argument("invalid peer IP address: " + ec.message());
    }
    h.connect_peer(lt::tcp::endpoint(addr, port));
}

void BridgeSession::add_url_seed(int64_t handle_id, rust::Str url) const {
    if (impl_->i2p_only) {
        throw std::runtime_error(
            "refusing clearnet HTTP add_url_seed while I2P-only isolation is active");
    }
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
    }
    h.add_url_seed(std::string(url));
}

TorrentStatusInfo BridgeSession::torrent_status(int64_t handle_id) const {
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        impl_->drain_alerts_locked();
        h = impl_->lookup_locked(handle_id);
    }
    lt::torrent_status st = h.status();
    auto ti = h.torrent_file();

    TorrentStatusInfo info{};
    info.handle_id = handle_id;
    info.name = rust::String::lossy(st.name);
    info.v1_infohash = rust::String::lossy(to_hex_v1(st.info_hashes));
    info.v2_infohash = rust::String::lossy(to_hex_v2(st.info_hashes));
    info.state_code = static_cast<uint8_t>(st.state);
    info.is_seeding = st.is_seeding;
    info.is_finished = st.is_finished;
    info.has_metadata = st.has_metadata;
    info.num_pieces = ti ? static_cast<uint32_t>(ti->num_pieces()) : 0;
    info.have_pieces = static_cast<uint32_t>(std::max(0, st.num_pieces));
    info.piece_length = ti ? static_cast<uint32_t>(ti->piece_length()) : 0;
    info.total_size = ti ? static_cast<uint64_t>(std::max<int64_t>(0, ti->total_size())) : 0;
    info.total_wanted = static_cast<uint64_t>(std::max<int64_t>(0, st.total_wanted));
    info.total_wanted_done = static_cast<uint64_t>(std::max<int64_t>(0, st.total_wanted_done));
    info.total_payload_download =
        static_cast<uint64_t>(std::max<int64_t>(0, st.total_payload_download));
    info.total_payload_upload =
        static_cast<uint64_t>(std::max<int64_t>(0, st.total_payload_upload));
    info.download_payload_rate = st.download_payload_rate;
    info.upload_payload_rate = st.upload_payload_rate;
    info.is_paused = (st.flags & lt::torrent_flags::paused) != lt::torrent_flags_t{};
    info.num_peers = st.num_peers;
    info.num_seeds = st.num_seeds;
    info.error_message = rust::String::lossy(st.errc ? st.errc.message() : "");
    return info;
}

rust::Vec<uint8_t> BridgeSession::export_torrent_bytes(int64_t handle_id) const {
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        h = impl_->lookup_locked(handle_id);
    }
    auto ti = h.torrent_file();
    if (!ti || !ti->is_valid()) {
        throw std::runtime_error("torrent metadata is not yet available (BEP 9 pending)");
    }

    lt::add_torrent_params atp;
    atp.ti = std::const_pointer_cast<lt::torrent_info>(ti);

    std::set<std::string> seen_trackers;
    for (const auto& tr : h.trackers()) {
        if (!tr.url.empty() && seen_trackers.insert(tr.url).second) {
            atp.trackers.push_back(tr.url);
            atp.tracker_tiers.push_back(tr.tier);
        }
    }

    std::set<std::string> seen_seeds;
    for (const auto& url : h.url_seeds()) {
        if (!url.empty() && seen_seeds.insert(url).second) {
            atp.url_seeds.push_back(url);
        }
    }

    std::vector<char> encoded =
        lt::write_torrent_file_buf(atp, lt::write_flags::allow_missing_piece_layer);

    rust::Vec<uint8_t> out;
    out.reserve(encoded.size());
    for (char c : encoded) {
        out.push_back(static_cast<uint8_t>(c));
    }
    return out;
}

rust::Vec<rust::String> BridgeSession::dht_get_peers_blocking(rust::Str infohash_hex,
                                                              uint32_t timeout_ms) const {
    if (impl_->i2p_only) {
        throw std::runtime_error(
            "refusing clearnet Mainline DHT call while I2P-only isolation is active");
    }
    std::string ih_str(infohash_hex);
    lt::sha1_hash ih = parse_dht_target_hash(ih_str);
    std::string norm_hex = bytes_to_hex(ih.data(), ih.size());
    auto waiter = std::make_shared<DhtPeersWaiter>();
    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        impl_->dht_peers_waiters[norm_hex].push_back(waiter);
    }
    auto cleanup = make_scope_exit([&]() {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        erase_waiter_from_map(impl_->dht_peers_waiters, norm_hex, waiter);
    });

    impl_->session->dht_get_peers(ih);

    auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(timeout_ms);
    std::unique_lock<std::mutex> lock(impl_->mutex);
    impl_->wait_until_locked(lock, deadline, [&]() { return !waiter->peers.empty(); });
    rust::Vec<rust::String> out;
    for (const auto& ep : waiter->peers) {
        out.push_back(rust::String::lossy(ep));
    }
    return out;
}

void BridgeSession::add_dht_node(rust::Str host, uint16_t port) const {
    if (impl_->i2p_only) {
        throw std::runtime_error(
            "refusing clearnet Mainline DHT call while I2P-only isolation is active");
    }
    impl_->session->add_dht_node(std::make_pair(std::string(host), static_cast<int>(port)));
}

void BridgeSession::dht_announce(rust::Str infohash_hex, uint16_t port, bool is_seed) const {
    if (impl_->i2p_only) {
        throw std::runtime_error(
            "refusing clearnet Mainline DHT call while I2P-only isolation is active");
    }
    lt::sha1_hash ih = parse_dht_target_hash(std::string(infohash_hex));
    lt::dht::announce_flags_t flags = is_seed ? lt::dht::announce::seed : lt::dht::announce_flags_t{};
    impl_->session->dht_announce(ih, static_cast<int>(port), flags);
}

DhtScrapeResult BridgeSession::dht_scrape_bep33_blocking(
    rust::Str infohash_hex,
    rust::Slice<const rust::String> extra_nodes,
    uint32_t timeout_ms) const {
    if (impl_->i2p_only) {
        throw std::runtime_error(
            "refusing clearnet Mainline DHT call while I2P-only isolation is active");
    }
    lt::sha1_hash ih = parse_dht_target_hash(std::string(infohash_hex));
    auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(timeout_ms);

    // 1. Gather live nodes from our local DHT routing table(s)
    std::vector<lt::udp::endpoint> frontier;
    std::set<std::string> seen_targets;
    auto push_target = [&](const lt::udp::endpoint& ep) {
        std::string k = endpoint_key(ep);
        if (seen_targets.insert(k).second) {
            frontier.push_back(ep);
        }
    };

    for (const auto& raw_ep : extra_nodes) {
        lt::udp::endpoint ep;
        if (try_parse_udp_endpoint(std::string(raw_ep), ep)) {
            push_target(ep);
        }
    }

    // Request local DHT node IDs and their live routing-table nodes
    std::vector<lt::sha1_hash> nids;
    {
        std::unique_lock<std::mutex> lock(impl_->mutex);
        impl_->drain_alerts_locked();
        if (!impl_->local_dht_nids.empty()) {
            nids = impl_->local_dht_nids;
        }
    }
    if (nids.empty()) {
        impl_->session->post_dht_stats();
        auto stats_deadline =
            std::min(deadline, std::chrono::steady_clock::now() + std::chrono::milliseconds(400));
        std::unique_lock<std::mutex> lock(impl_->mutex);
        impl_->wait_until_locked(lock, stats_deadline, [&]() { return !impl_->local_dht_nids.empty(); });
        nids = impl_->local_dht_nids;
    }

    if (!nids.empty()) {
        auto live_waiter = std::make_shared<LiveNodesWaiter>();
        {
            std::lock_guard<std::mutex> lock(impl_->mutex);
            impl_->live_nodes_waiters.push_back(live_waiter);
        }
        auto live_cleanup = make_scope_exit([&]() {
            std::lock_guard<std::mutex> lock(impl_->mutex);
            erase_waiter_from_vec(impl_->live_nodes_waiters, live_waiter);
        });
        for (const auto& nid : nids) {
            impl_->session->dht_live_nodes(nid);
        }
        auto live_deadline =
            std::min(deadline, std::chrono::steady_clock::now() + std::chrono::milliseconds(400));
        std::unique_lock<std::mutex> lock(impl_->mutex);
        if (impl_->wait_until_locked(lock, live_deadline, [&]() { return live_waiter->ready; })) {
            for (const auto& ep : live_waiter->nodes) {
                push_target(ep);
            }
        }
    }

    DhtScrapeResult result{};
    std::array<uint8_t, 256> merged_bfsd{};
    std::array<uint8_t, 256> merged_bfpe{};
    std::set<std::string> unique_compact_peers;
    std::set<std::string> queried_endpoints;

    // 2. Run up to 2 iterative KRPC `get_peers` (scrape=1) rounds per BEP 33
    for (int round = 0; round < 2 && std::chrono::steady_clock::now() < deadline; ++round) {
        std::vector<lt::udp::endpoint> batch;
        for (const auto& ep : frontier) {
            if (batch.size() >= 16) {
                break;
            }
            if (queried_endpoints.insert(endpoint_key(ep)).second) {
                batch.push_back(ep);
            }
        }
        if (batch.empty()) {
            break;
        }

        std::vector<std::pair<uint64_t, std::shared_ptr<DirectScrapeReply>>> pending;
        pending.reserve(batch.size());
        auto round_cleanup = make_scope_exit([&]() {
            std::lock_guard<std::mutex> lock(impl_->mutex);
            for (const auto& entry : pending) {
                impl_->direct_waiters.erase(entry.first);
            }
        });

        for (const auto& ep : batch) {
            uint64_t req_id = 0;
            auto rep = std::make_shared<DirectScrapeReply>();
            {
                std::lock_guard<std::mutex> lock(impl_->mutex);
                req_id = impl_->next_direct_req_id++;
                impl_->direct_waiters[req_id] = rep;
                pending.emplace_back(req_id, std::move(rep));
            }
            lt::entry req(lt::entry::dictionary_t);
            req["q"] = "get_peers";
            lt::entry& args = req["a"];
            args["info_hash"] = std::string(ih.data(), 20);
            args["scrape"] = 1;

            impl_->session->dht_direct_request(
                ep,
                req,
                lt::client_data_t(reinterpret_cast<uint64_t*>(static_cast<uintptr_t>(req_id))));
            result.nodes_queried += 1;
        }

        auto round_deadline = std::min(
            deadline,
            std::chrono::steady_clock::now() +
                std::chrono::milliseconds(std::max<uint32_t>(500, timeout_ms / 2)));

        std::vector<lt::udp::endpoint> next_frontier;
        {
            std::unique_lock<std::mutex> lock(impl_->mutex);
            impl_->wait_until_locked(lock, round_deadline, [&]() {
                for (const auto& entry : pending) {
                    if (!entry.second->done) {
                        return false;
                    }
                }
                return true;
            });
            for (const auto& entry : pending) {
                impl_->direct_waiters.erase(entry.first);
                const DirectScrapeReply& rep = *entry.second;
                if (!rep.done) {
                    continue;
                }
                if (rep.responded) {
                    result.nodes_responded += 1;
                }
                if (rep.has_bfsd) {
                    result.has_bfsd = true;
                    for (size_t i = 0; i < 256; ++i) {
                        merged_bfsd[i] |= rep.bfsd[i];
                    }
                }
                if (rep.has_bfpe) {
                    result.has_bfpe = true;
                    for (size_t i = 0; i < 256; ++i) {
                        merged_bfpe[i] |= rep.bfpe[i];
                    }
                }
                for (const auto& p : rep.compact_peers) {
                    unique_compact_peers.insert(p);
                }
                for (const auto& closer : rep.closer_nodes) {
                    if (seen_targets.insert(endpoint_key(closer)).second) {
                        next_frontier.push_back(closer);
                    }
                }
            }
        }
        round_cleanup.active = false;
        frontier = std::move(next_frontier);
    }

    if (result.has_bfsd) {
        result.bfsd.reserve(256);
        for (uint8_t b : merged_bfsd) {
            result.bfsd.push_back(b);
        }
    }
    if (result.has_bfpe) {
        result.bfpe.reserve(256);
        for (uint8_t b : merged_bfpe) {
            result.bfpe.push_back(b);
        }
    }
    result.compact_peers_count = static_cast<uint32_t>(unique_compact_peers.size());
    return result;
}

uint32_t BridgeSession::dht_put_mutable_bep44(rust::Slice<const uint8_t> public_key,
                                              rust::Str salt,
                                              int64_t seq,
                                              rust::Slice<const uint8_t> bencoded_value,
                                              rust::Slice<const uint8_t> signature,
                                              uint32_t timeout_ms) const {
    if (impl_->i2p_only) {
        throw std::runtime_error(
            "refusing clearnet Mainline DHT call while I2P-only isolation is active");
    }
    if (public_key.size() != 32) {
        throw std::invalid_argument("BEP 44 public_key must be exactly 32 bytes");
    }
    if (signature.size() != 64) {
        throw std::invalid_argument("BEP 44 Ed25519 signature must be exactly 64 bytes");
    }
    if (bencoded_value.empty() || bencoded_value.size() > 1000) {
        throw std::invalid_argument("BEP 44 bencoded value must be 1..=1000 bytes");
    }

    lt::error_code ec;
    lt::bdecode_node decoded = lt::bdecode(
        lt::span<const char>(reinterpret_cast<const char*>(bencoded_value.data()),
                             static_cast<std::ptrdiff_t>(bencoded_value.size())),
        ec);
    if (ec) {
        throw std::invalid_argument("invalid bencoded BEP 44 value: " + ec.message());
    }
    lt::entry target_entry;
    target_entry = decoded;

    std::array<char, 32> pk{};
    for (size_t i = 0; i < 32; ++i) {
        pk[i] = static_cast<char>(public_key[i]);
    }
    std::array<char, 64> sig{};
    for (size_t i = 0; i < 64; ++i) {
        sig[i] = static_cast<char>(signature[i]);
    }
    std::string salt_str(salt);
    std::string cache_key = mutable_cache_key(pk, salt_str);
    auto waiter = std::make_shared<DhtPutWaiter>();
    waiter->expected_seq = seq;

    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        impl_->dht_put_waiters[cache_key].push_back(waiter);
    }
    auto cleanup = make_scope_exit([&]() {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        erase_waiter_from_map(impl_->dht_put_waiters, cache_key, waiter);
    });

    impl_->session->dht_put_item(
        pk,
        [target_entry, sig, seq](lt::entry& item,
                                 std::array<char, 64>& out_sig,
                                 std::int64_t& out_seq,
                                 std::string const& /*salt*/) {
            item = target_entry;
            out_sig = sig;
            out_seq = seq;
        },
        salt_str);

    auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(timeout_ms);
    std::unique_lock<std::mutex> lock(impl_->mutex);
    impl_->wait_until_locked(lock, deadline, [&]() { return waiter->done; });
    return waiter->done ? waiter->num_success : 0;
}

DhtMutableItem BridgeSession::dht_get_mutable_bep44(rust::Slice<const uint8_t> public_key,
                                                    rust::Str salt,
                                                    uint32_t timeout_ms) const {
    if (impl_->i2p_only) {
        throw std::runtime_error(
            "refusing clearnet Mainline DHT call while I2P-only isolation is active");
    }
    if (public_key.size() != 32) {
        throw std::invalid_argument("BEP 44 public_key must be exactly 32 bytes");
    }
    std::array<char, 32> pk{};
    for (size_t i = 0; i < 32; ++i) {
        pk[i] = static_cast<char>(public_key[i]);
    }
    std::string salt_str(salt);
    std::string cache_key = mutable_cache_key(pk, salt_str);
    auto waiter = std::make_shared<DhtMutableWaiter>();

    {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        impl_->dht_mutable_waiters[cache_key].push_back(waiter);
    }
    auto cleanup = make_scope_exit([&]() {
        std::lock_guard<std::mutex> lock(impl_->mutex);
        erase_waiter_from_map(impl_->dht_mutable_waiters, cache_key, waiter);
    });

    impl_->session->dht_get_item(pk, salt_str);

    auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(timeout_ms);
    std::unique_lock<std::mutex> lock(impl_->mutex);
    impl_->wait_until_locked(
        lock,
        deadline,
        [&]() { return waiter->has_value && waiter->best.authoritative; });

    DhtMutableItem out{};
    if (waiter->has_value && waiter->best.found) {
        out.found = true;
        out.authoritative = waiter->best.authoritative;
        out.seq = waiter->best.seq;
        out.salt = rust::String::lossy(waiter->best.salt);
        for (char c : waiter->best.key) {
            out.public_key.push_back(static_cast<uint8_t>(c));
        }
        for (char c : waiter->best.signature) {
            out.signature.push_back(static_cast<uint8_t>(c));
        }
        for (uint8_t b : waiter->best.bencoded_value) {
            out.bencoded_value.push_back(b);
        }
    }
    return out;
}

std::unique_ptr<BridgeSession> create_session(const SessionConfig& cfg) {
    return std::make_unique<BridgeSession>(cfg);
}

CreatedTorrent create_torrent_from_path(const CreateTorrentOptions& opts) {
    std::filesystem::path src(std::string(opts.source_path));
    if (!std::filesystem::exists(src)) {
        throw std::runtime_error("source path does not exist: " + src.string());
    }

    lt::create_flags_t flags = opts.v2_only ? lt::create_torrent::v2_only : lt::create_flags_t{};
#if LIBTORRENT_VERSION_NUM >= 20100
    auto files = lt::list_files(src.string(), flags);
    if (files.empty()) {
        throw std::runtime_error("no files found at source path: " + src.string());
    }
    lt::create_torrent ct(std::move(files), opts.piece_size, flags);
#else
    lt::file_storage fs;
    lt::add_files(fs, src.string());
    if (fs.num_files() == 0) {
        throw std::runtime_error("no files found at source path: " + src.string());
    }
    lt::create_torrent ct(fs, opts.piece_size, flags);
#endif

    if (!opts.comment.empty()) {
        ct.set_comment(std::string(opts.comment).c_str());
    }
    if (!opts.creator.empty()) {
        ct.set_creator(std::string(opts.creator).c_str());
    }
    for (const auto& seed_url : opts.web_seeds) {
        ct.add_url_seed(std::string(seed_url));
    }

    std::string parent_dir = src.parent_path().empty() ? "." : src.parent_path().string();
    lt::error_code ec;
    lt::set_piece_hashes(ct, parent_dir, ec);
    if (ec) {
        throw std::runtime_error("set_piece_hashes failed: " + ec.message());
    }

    std::vector<char> encoded;
    lt::bencode(std::back_inserter(encoded), ct.generate());

    lt::add_torrent_params parsed;
    try {
        parsed = lt::load_torrent_buffer(
            lt::span<const char>(encoded.data(), static_cast<std::ptrdiff_t>(encoded.size())));
    } catch (const std::exception& e) {
        throw std::runtime_error(std::string("generated torrent verification failed: ") + e.what());
    }
    if (!parsed.ti) {
        throw std::runtime_error("generated torrent verification failed: missing torrent_info");
    }
    const auto& ti = *parsed.ti;

    CreatedTorrent out{};
    out.torrent_bytes.reserve(encoded.size());
    for (char c : encoded) {
        out.torrent_bytes.push_back(static_cast<uint8_t>(c));
    }
    out.v1_infohash = rust::String::lossy(to_hex_v1(ti.info_hashes()));
    out.v2_infohash = rust::String::lossy(to_hex_v2(ti.info_hashes()));
    out.piece_length = static_cast<uint32_t>(ti.piece_length());
    out.num_pieces = static_cast<uint32_t>(ti.num_pieces());
    out.total_size = static_cast<uint64_t>(std::max<int64_t>(0, ti.total_size()));
    return out;
}

rust::String libtorrent_version() {
    return rust::String::lossy(lt::version());
}

}  // namespace libtorrent_bridge
