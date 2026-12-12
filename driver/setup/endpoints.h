// Naming the driver's audio endpoints (PKEY_Device_DeviceDesc), shared by
// the `name-endpoints` command and the naming service.
#pragma once

#include <windows.h>
#include <string>

#include "crossfade.h"

// The default description of each Crossfade endpoint ("Crossfade Channel 3",
// "Crossfade Stream Mix", ...).
std::wstring DefaultEndpointName(const std::wstring& ref);

// Name the Crossfade endpoints. `channelNames[i]` is the wanted description
// of render slot i+1 and `micNames[i]` that of microphone slot i+1, or empty
// for the default. Waits up to `waitMs` for all endpoints to appear (drivers
// from before the microphone pool have only two microphones). COM must be
// initialized on the calling thread. Returns the number of Crossfade
// endpoints found; `verbose` prints each rename.
int NameEndpoints(const std::wstring (&channelNames)[CF_RENDER_SLOTS],
                  const std::wstring (&micNames)[CF_MIC_SLOTS], DWORD waitMs, bool verbose);

// What an audio endpoint records about its device's driver installation
// when Windows builds it: an undocumented string naming the installed
// driver ("oem12.inf:<hash>:<section>:<version>:<hardware id>") and
// DEVPKEY_Device_InstallDate. When either no longer matches the device,
// Windows takes the device for reinstalled and replaces the endpoint with a
// new one under a new ID.
struct DriverInstall {
    std::wstring driver;
    FILETIME date = {};
};

// Make the endpoints that recorded installation `from` record `to`, so
// Windows keeps them (and their IDs) once the device restarts on its new
// driver. COM must be initialized on the calling thread. Returns the number
// of endpoints updated.
int CarryEndpointsOver(const DriverInstall& from, const DriverInstall& to);
