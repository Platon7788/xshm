// Только проверка ABI при сборке: не новая реализация протокола и не shim.
// abi_generated.h создаёт build/abi.rs из объявлений src/lib.rs.
#include <xipc/xipc.h>
_Static_assert(XIPC_VERSION_MAJOR == 3, "xipc 3.0.0 or newer (3.x) required");
#include "abi_generated.h"
