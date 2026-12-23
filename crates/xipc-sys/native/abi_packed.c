// Размер структур без промежутков выравнивания равен сумме размеров полей:
// так видно поле, добавленное в C на место промежутка.
// abi_packed.h создаёт build/abi.rs из объявлений src/lib.rs.
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
// Системные заголовки выше: их раскладку менять нельзя.
#pragma pack(push, 1)
#include <xipc/xipc.h>
#pragma pack(pop)
#include "abi_packed.h"
