#pragma once
#include <string>
// YDF matches a label by regular expression, so escape all but letters, digits, _ and non-ASCII.
inline std::string EscapeRegex(const std::string& s) {
  std::string o;
  for (unsigned char c : s) { if (!(isalnum(c) || c == '_' || c >= 0x80)) o += '\\'; o += (char)c; }
  return o;
}
