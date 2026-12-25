#pragma once

#include <string>
#include <string_view>
#include <vector>

namespace eillance::transport {

struct ParsedTurnServer {
  std::string url;
  std::string username;
  std::string credential;
};

[[nodiscard]] auto GetDefaultBootstrapNodeUrls() -> std::string;
[[nodiscard]] auto ParseUrls(std::string_view input) -> std::vector<std::string>;

/// Bootstrap nodes a bootstrap node has to connect to: the default ones followed by the custom ones, or, if isolated,
/// the custom ones only. Isolated nodes never get a default node, not even if it is listed explicitly.
[[nodiscard]] auto GetPeerBootstrapNodeUrls(std::string_view custom_urls, bool isolated) -> std::vector<std::string>;
[[nodiscard]] auto ParseTurnServers(std::string_view input) -> std::vector<ParsedTurnServer>;

}  // namespace eillance::transport
