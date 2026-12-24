// Только проверка ABI при сборке: не новая реализация протокола и не shim.
// abi_generated.h создаёт build/abi.rs из объявлений src/lib.rs.
#include <xipc/xipc.h>
_Static_assert(XIPC_VERSION_MAJOR == 2 &&
                   (XIPC_VERSION_MINOR > 3 || (XIPC_VERSION_MINOR == 3 && XIPC_VERSION_PATCH >= 1)),
               "xipc 2.3.1 or newer (2.x) required");
#include "abi_generated.h"
