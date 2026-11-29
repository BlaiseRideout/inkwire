#include "inkwire/pyrowave_stage.h"

#if !INKWIRE_WITH_PYROWAVE
namespace inkwire {
std::unique_ptr<PyroWaveStage> PyroWaveStage::create(VkContext *) { return nullptr; }
}  // namespace inkwire
#endif
