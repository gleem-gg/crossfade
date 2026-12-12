# Linux build of crossfade-vsthost: a test harness for the host's core
# (plugin loading, processing, state, the protocol). The real target is
# Windows (vsthost.vcxproj, built by build.ps1); the Linux build has no
# editor windows.
#
#   make            # fetch the SDK (once), build build/linux/crossfade-vsthost
#   make test       # plus the harness: PLUGIN=/usr/lib64/vst3/x.vst3 make test

SDK      := vst3sdk
OUT      := build/linux
CXX      ?= g++
CXXFLAGS ?= -O2 -g
CXXFLAGS += -std=c++17 -Wall -Wextra -Iinclude -I$(SDK) -DRELEASE=1
LDLIBS   := -ldl -lpthread -lrt

SDK_SOURCES := \
	$(SDK)/pluginterfaces/base/coreiids.cpp \
	$(SDK)/pluginterfaces/base/funknown.cpp \
	$(SDK)/pluginterfaces/base/ustring.cpp \
	$(SDK)/public.sdk/source/common/commonstringconvert.cpp \
	$(SDK)/public.sdk/source/common/memorystream.cpp \
	$(SDK)/public.sdk/source/vst/hosting/hostclasses.cpp \
	$(SDK)/public.sdk/source/vst/hosting/module.cpp \
	$(SDK)/public.sdk/source/vst/hosting/module_linux.cpp \
	$(SDK)/public.sdk/source/vst/hosting/parameterchanges.cpp \
	$(SDK)/public.sdk/source/vst/hosting/pluginterfacesupport.cpp \
	$(SDK)/public.sdk/source/vst/hosting/processdata.cpp \
	$(SDK)/public.sdk/source/vst/utility/stringconvert.cpp \
	$(SDK)/public.sdk/source/vst/vstinitiids.cpp

HOST_SOURCES := src/main.cpp src/rack.cpp src/transport.cpp src/textconv.cpp src/editor_none.cpp

SDK_OBJECTS  := $(patsubst $(SDK)/%.cpp,$(OUT)/sdk/%.o,$(SDK_SOURCES))
HOST_OBJECTS := $(patsubst src/%.cpp,$(OUT)/%.o,$(HOST_SOURCES))

all: $(OUT)/crossfade-vsthost

$(SDK)/public.sdk/.git:
	./fetch-sdk.sh $(SDK)

$(SDK_SOURCES): | $(SDK)/public.sdk/.git

$(OUT)/sdk/%.o: $(SDK)/%.cpp | $(SDK)/public.sdk/.git
	@mkdir -p $(dir $@)
	$(CXX) $(CXXFLAGS) -w -c $< -o $@

$(OUT)/%.o: src/%.cpp src/*.h include/cfvst.h | $(SDK)/public.sdk/.git
	@mkdir -p $(dir $@)
	$(CXX) $(CXXFLAGS) -Werror -c $< -o $@

$(OUT)/crossfade-vsthost: $(HOST_OBJECTS) $(SDK_OBJECTS)
	$(CXX) $(CXXFLAGS) $^ -o $@ $(LDLIBS)

$(OUT)/test-host: test/test_host.cpp $(OUT)/transport.o $(OUT)/textconv.o src/*.h include/cfvst.h
	$(CXX) $(CXXFLAGS) -Werror test/test_host.cpp $(OUT)/transport.o $(OUT)/textconv.o -o $@ $(LDLIBS)

test: $(OUT)/crossfade-vsthost $(OUT)/test-host
	$(OUT)/test-host $(OUT)/crossfade-vsthost $(PLUGIN)

clean:
	rm -rf build

.PHONY: all test clean
