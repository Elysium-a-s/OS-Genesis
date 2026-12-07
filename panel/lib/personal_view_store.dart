import 'dart:convert';

import 'package:flutter_secure_storage/flutter_secure_storage.dart';

/// A member's preferred starting room on this device. It is not a shared
/// household setting and never travels to the Genesis API.
abstract class GenesisPersonalViewStore {
  Future<String?> read(String householdId, String actorId);
  Future<void> write(String householdId, String actorId, String? areaId);
}

class InMemoryPersonalViewStore implements GenesisPersonalViewStore {
  final Map<String, String> _areas = {};

  String _key(String householdId, String actorId) =>
      jsonEncode([householdId, actorId]);

  @override
  Future<String?> read(String householdId, String actorId) async =>
      _areas[_key(householdId, actorId)];

  @override
  Future<void> write(String householdId, String actorId, String? areaId) async {
    final key = _key(householdId, actorId);
    if (areaId == null) {
      _areas.remove(key);
    } else {
      _areas[key] = areaId;
    }
  }
}

class SecurePersonalViewStore implements GenesisPersonalViewStore {
  SecurePersonalViewStore({FlutterSecureStorage? storage})
      : _storage = storage ?? const FlutterSecureStorage();

  final FlutterSecureStorage _storage;

  String _key(String householdId, String actorId) =>
      'genesis_personal_area_${base64Url.encode(utf8.encode(jsonEncode([
            householdId,
            actorId,
          ])))}';

  @override
  Future<String?> read(String householdId, String actorId) async {
    try {
      return await _storage.read(key: _key(householdId, actorId));
    } catch (_) {
      return null;
    }
  }

  @override
  Future<void> write(String householdId, String actorId, String? areaId) async {
    try {
      final key = _key(householdId, actorId);
      if (areaId == null) {
        await _storage.delete(key: key);
      } else {
        await _storage.write(key: key, value: areaId);
      }
    } catch (_) {
      // The current selection still works; it just will not survive a restart.
    }
  }
}
