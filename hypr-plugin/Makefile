# Build against the installed Hyprland's headers (pkg-config hyprland), as hyprland-plugins does.
# The .so only loads into the exact Hyprland build those headers came from.

CXX ?= g++
ifneq (,$(findstring g++,$(CXX)))
    EXTRA_FLAGS = --no-gnu-unique
else
    EXTRA_FLAGS =
endif

CXXFLAGS ?= -O2 -fvisibility=hidden
CXXFLAGS += -shared -fPIC -std=c++2b -Wall -Wno-c++11-narrowing -Wno-unused-parameter
INCLUDES = `pkg-config --cflags pixman-1 libdrm hyprland libinput libudev wayland-server xkbcommon`
LIBS =

SRC = main.cpp
TARGET = xrwarp.so

all: check

$(TARGET): $(SRC)
	$(CXX) $(CXXFLAGS) $(LDFLAGS) $(EXTRA_FLAGS) $(INCLUDES) $^ -o $@ $(LIBS)

# Every symbol the plugin needs must be one Hyprland (or a library it loads) exports: a missing
# one isn't looked up until it is first called, and then Hyprland dies (symbol lookup error).
# A plugin that fails is renamed xrwarp.so.bad, so it can't be loaded by mistake.
HYPRLAND_BIN ?= $(shell command -v Hyprland)
check: $(TARGET)
	@./check-symbols.sh $(TARGET) $(HYPRLAND_BIN) || { mv $(TARGET) $(TARGET).bad; exit 1; }

clean:
	rm -f ./$(TARGET) ./$(TARGET).bad

.PHONY: all clean check
