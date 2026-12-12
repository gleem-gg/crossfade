// UTF-8 <-> UTF-16 helpers: the protocol is UTF-8, VST3 strings are
// UTF-16, and so are Windows paths.
#pragma once

#include <string>

#include "pluginterfaces/base/fstrdefs.h"
#include "pluginterfaces/vst/vsttypes.h"

std::string narrow(const Steinberg::char16* s);
std::u16string toU16(const std::string& s);

#ifdef _WIN32
std::wstring widen(const std::string& s);
std::string narrow(const std::wstring& s);
#endif
