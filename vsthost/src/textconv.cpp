#include "textconv.h"

#include <cstdint>

namespace {

void appendUtf8(std::string& out, uint32_t cp) {
    if (cp < 0x80) {
        out += static_cast<char>(cp);
    } else if (cp < 0x800) {
        out += static_cast<char>(0xC0 | (cp >> 6));
        out += static_cast<char>(0x80 | (cp & 0x3F));
    } else if (cp < 0x10000) {
        out += static_cast<char>(0xE0 | (cp >> 12));
        out += static_cast<char>(0x80 | ((cp >> 6) & 0x3F));
        out += static_cast<char>(0x80 | (cp & 0x3F));
    } else {
        out += static_cast<char>(0xF0 | (cp >> 18));
        out += static_cast<char>(0x80 | ((cp >> 12) & 0x3F));
        out += static_cast<char>(0x80 | ((cp >> 6) & 0x3F));
        out += static_cast<char>(0x80 | (cp & 0x3F));
    }
}

template <typename C>
std::string narrowImpl(const C* s) {
    std::string out;
    if (!s)
        return out;
    for (size_t i = 0; s[i]; i++) {
        uint32_t c = static_cast<uint16_t>(s[i]);
        if (c >= 0xD800 && c < 0xDC00 && s[i + 1]) {
            uint32_t lo = static_cast<uint16_t>(s[i + 1]);
            if (lo >= 0xDC00 && lo < 0xE000) {
                c = 0x10000 + ((c - 0xD800) << 10) + (lo - 0xDC00);
                i++;
            }
        }
        appendUtf8(out, c);
    }
    return out;
}

template <typename S>
S widenImpl(const std::string& s) {
    S out;
    size_t i = 0;
    while (i < s.size()) {
        auto b = static_cast<unsigned char>(s[i]);
        uint32_t cp;
        int extra;
        if (b < 0x80) {
            cp = b;
            extra = 0;
        } else if ((b & 0xE0) == 0xC0) {
            cp = b & 0x1F;
            extra = 1;
        } else if ((b & 0xF0) == 0xE0) {
            cp = b & 0x0F;
            extra = 2;
        } else {
            cp = b & 0x07;
            extra = 3;
        }
        i++;
        for (int k = 0; k < extra && i < s.size(); k++, i++)
            cp = (cp << 6) | (static_cast<unsigned char>(s[i]) & 0x3F);
        if (cp >= 0x10000) {
            cp -= 0x10000;
            out += static_cast<typename S::value_type>(0xD800 + (cp >> 10));
            out += static_cast<typename S::value_type>(0xDC00 + (cp & 0x3FF));
        } else {
            out += static_cast<typename S::value_type>(cp);
        }
    }
    return out;
}

} // namespace

std::string narrow(const Steinberg::char16* s) {
    return narrowImpl(s);
}

std::u16string toU16(const std::string& s) {
    return widenImpl<std::u16string>(s);
}

#ifdef _WIN32
std::wstring widen(const std::string& s) {
    return widenImpl<std::wstring>(s);
}

std::string narrow(const std::wstring& s) {
    return narrowImpl(s.c_str());
}
#endif
