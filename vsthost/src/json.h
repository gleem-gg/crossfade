// A small JSON value with a parser and serializer: just enough for the
// line protocol with Crossfade (see main.cpp), without a dependency.
#pragma once

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <map>
#include <memory>
#include <string>
#include <vector>

namespace json {

class Value {
public:
    enum class Type { Null, Bool, Number, String, Array, Object };

    Value() = default;
    Value(std::nullptr_t) {}
    Value(bool b) : type_(Type::Bool), bool_(b) {}
    Value(double n) : type_(Type::Number), num_(n) {}
    Value(int n) : type_(Type::Number), num_(n) {}
    Value(int64_t n) : type_(Type::Number), num_(static_cast<double>(n)) {}
    Value(uint32_t n) : type_(Type::Number), num_(n) {}
    Value(uint64_t n) : type_(Type::Number), num_(static_cast<double>(n)) {}
    Value(const char* s) : type_(Type::String), str_(s) {}
    Value(std::string s) : type_(Type::String), str_(std::move(s)) {}

    static Value array() {
        Value v;
        v.type_ = Type::Array;
        return v;
    }
    static Value object() {
        Value v;
        v.type_ = Type::Object;
        return v;
    }

    Type type() const { return type_; }
    bool isNull() const { return type_ == Type::Null; }
    bool isNumber() const { return type_ == Type::Number; }
    bool isString() const { return type_ == Type::String; }
    bool isArray() const { return type_ == Type::Array; }
    bool isObject() const { return type_ == Type::Object; }

    bool asBool(bool def = false) const { return type_ == Type::Bool ? bool_ : def; }
    double asNumber(double def = 0) const { return type_ == Type::Number ? num_ : def; }
    const std::string& asString() const {
        static const std::string empty;
        return type_ == Type::String ? str_ : empty;
    }
    const std::vector<Value>& items() const {
        static const std::vector<Value> empty;
        return type_ == Type::Array ? arr_ : empty;
    }
    const std::map<std::string, Value>& members() const {
        static const std::map<std::string, Value> empty;
        return type_ == Type::Object ? obj_ : empty;
    }

    /// Member lookup; a missing member (or a non-object) yields null.
    const Value& operator[](const std::string& key) const {
        static const Value null;
        if (type_ != Type::Object)
            return null;
        auto it = obj_.find(key);
        return it == obj_.end() ? null : it->second;
    }

    Value& set(const std::string& key, Value v) {
        type_ = Type::Object;
        return obj_[key] = std::move(v);
    }
    void push(Value v) {
        type_ = Type::Array;
        arr_.push_back(std::move(v));
    }

    std::string dump() const {
        std::string out;
        write(out);
        return out;
    }

    /// Parse a complete document; false on any syntax error.
    static bool parse(const std::string& text, Value& out) {
        size_t pos = 0;
        if (!parseValue(text, pos, out, 0))
            return false;
        skipSpace(text, pos);
        return pos == text.size();
    }

private:
    void write(std::string& out) const {
        switch (type_) {
        case Type::Null:
            out += "null";
            break;
        case Type::Bool:
            out += bool_ ? "true" : "false";
            break;
        case Type::Number: {
            if (num_ != num_ || num_ - num_ != 0) { // NaN or infinite
                out += "null";
                break;
            }
            char buf[32];
            if (num_ == static_cast<double>(static_cast<int64_t>(num_)) && num_ < 9e15 &&
                num_ > -9e15)
                std::snprintf(buf, sizeof buf, "%lld", static_cast<long long>(num_));
            else
                std::snprintf(buf, sizeof buf, "%.17g", num_);
            out += buf;
            break;
        }
        case Type::String:
            writeString(out, str_);
            break;
        case Type::Array: {
            out += '[';
            bool first = true;
            for (const auto& v : arr_) {
                if (!first)
                    out += ',';
                first = false;
                v.write(out);
            }
            out += ']';
            break;
        }
        case Type::Object: {
            out += '{';
            bool first = true;
            for (const auto& [k, v] : obj_) {
                if (!first)
                    out += ',';
                first = false;
                writeString(out, k);
                out += ':';
                v.write(out);
            }
            out += '}';
            break;
        }
        }
    }

    static void writeString(std::string& out, const std::string& s) {
        out += '"';
        for (unsigned char c : s) {
            switch (c) {
            case '"':
                out += "\\\"";
                break;
            case '\\':
                out += "\\\\";
                break;
            case '\n':
                out += "\\n";
                break;
            case '\r':
                out += "\\r";
                break;
            case '\t':
                out += "\\t";
                break;
            default:
                if (c < 0x20) {
                    char buf[8];
                    std::snprintf(buf, sizeof buf, "\\u%04x", c);
                    out += buf;
                } else {
                    out += static_cast<char>(c);
                }
            }
        }
        out += '"';
    }

    static void skipSpace(const std::string& s, size_t& pos) {
        while (pos < s.size() && (s[pos] == ' ' || s[pos] == '\t' || s[pos] == '\n' || s[pos] == '\r'))
            pos++;
    }

    static bool literal(const std::string& s, size_t& pos, const char* word) {
        size_t n = std::char_traits<char>::length(word);
        if (s.compare(pos, n, word) != 0)
            return false;
        pos += n;
        return true;
    }

    static void appendUtf8(std::string& out, uint32_t cp) {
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

    static bool hex4(const std::string& s, size_t& pos, uint32_t& out) {
        if (pos + 4 > s.size())
            return false;
        out = 0;
        for (int i = 0; i < 4; i++) {
            char c = s[pos++];
            out <<= 4;
            if (c >= '0' && c <= '9')
                out |= c - '0';
            else if (c >= 'a' && c <= 'f')
                out |= c - 'a' + 10;
            else if (c >= 'A' && c <= 'F')
                out |= c - 'A' + 10;
            else
                return false;
        }
        return true;
    }

    static bool parseString(const std::string& s, size_t& pos, std::string& out) {
        if (pos >= s.size() || s[pos] != '"')
            return false;
        pos++;
        while (pos < s.size()) {
            char c = s[pos++];
            if (c == '"')
                return true;
            if (c != '\\') {
                out += c;
                continue;
            }
            if (pos >= s.size())
                return false;
            char e = s[pos++];
            switch (e) {
            case '"':
            case '\\':
            case '/':
                out += e;
                break;
            case 'b':
                out += '\b';
                break;
            case 'f':
                out += '\f';
                break;
            case 'n':
                out += '\n';
                break;
            case 'r':
                out += '\r';
                break;
            case 't':
                out += '\t';
                break;
            case 'u': {
                uint32_t cp;
                if (!hex4(s, pos, cp))
                    return false;
                if (cp >= 0xD800 && cp < 0xDC00 && s.compare(pos, 2, "\\u") == 0) {
                    size_t save = pos;
                    pos += 2;
                    uint32_t lo;
                    if (hex4(s, pos, lo) && lo >= 0xDC00 && lo < 0xE000)
                        cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                    else
                        pos = save;
                }
                appendUtf8(out, cp);
                break;
            }
            default:
                return false;
            }
        }
        return false;
    }

    static bool parseValue(const std::string& s, size_t& pos, Value& out, int depth) {
        if (depth > 64)
            return false;
        skipSpace(s, pos);
        if (pos >= s.size())
            return false;
        char c = s[pos];
        if (c == '{') {
            pos++;
            out = object();
            skipSpace(s, pos);
            if (pos < s.size() && s[pos] == '}') {
                pos++;
                return true;
            }
            for (;;) {
                skipSpace(s, pos);
                std::string key;
                if (!parseString(s, pos, key))
                    return false;
                skipSpace(s, pos);
                if (pos >= s.size() || s[pos] != ':')
                    return false;
                pos++;
                Value v;
                if (!parseValue(s, pos, v, depth + 1))
                    return false;
                out.obj_[key] = std::move(v);
                skipSpace(s, pos);
                if (pos < s.size() && s[pos] == ',') {
                    pos++;
                    continue;
                }
                if (pos < s.size() && s[pos] == '}') {
                    pos++;
                    return true;
                }
                return false;
            }
        }
        if (c == '[') {
            pos++;
            out = array();
            skipSpace(s, pos);
            if (pos < s.size() && s[pos] == ']') {
                pos++;
                return true;
            }
            for (;;) {
                Value v;
                if (!parseValue(s, pos, v, depth + 1))
                    return false;
                out.arr_.push_back(std::move(v));
                skipSpace(s, pos);
                if (pos < s.size() && s[pos] == ',') {
                    pos++;
                    continue;
                }
                if (pos < s.size() && s[pos] == ']') {
                    pos++;
                    return true;
                }
                return false;
            }
        }
        if (c == '"') {
            std::string str;
            if (!parseString(s, pos, str))
                return false;
            out = Value(std::move(str));
            return true;
        }
        if (literal(s, pos, "true")) {
            out = Value(true);
            return true;
        }
        if (literal(s, pos, "false")) {
            out = Value(false);
            return true;
        }
        if (literal(s, pos, "null")) {
            out = Value();
            return true;
        }
        size_t start = pos;
        if (pos < s.size() && s[pos] == '-')
            pos++;
        while (pos < s.size() && ((s[pos] >= '0' && s[pos] <= '9') || s[pos] == '.' ||
                                  s[pos] == 'e' || s[pos] == 'E' || s[pos] == '+' ||
                                  s[pos] == '-'))
            pos++;
        if (pos == start)
            return false;
        std::string num = s.substr(start, pos - start);
        char* end = nullptr;
        double d = std::strtod(num.c_str(), &end);
        if (!end || *end != '\0')
            return false;
        out = Value(d);
        return true;
    }

    Type type_ = Type::Null;
    bool bool_ = false;
    double num_ = 0;
    std::string str_;
    std::vector<Value> arr_;
    std::map<std::string, Value> obj_;
};

} // namespace json
